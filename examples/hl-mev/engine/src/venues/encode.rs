//! Calldata encoding for FlashArbHL (execute, executeFlash, executeCoreWriter, executeSwapAndSpotSend)
//! and shared canonical 1 + 65*N packed swap step encoding used identically by BOTH
//! FlashLiquidatorHL (swapPlan) and FlashArbHL.executeSwapAndSpotSend (packedSteps).

use crate::limits::MAX_STEPS_PER_TX;
use crate::types::*;
use alloy_primitives::{Address, Bytes, U256};
use alloy_sol_types::{SolCall, sol};

/// Maximum steps permitted in the canonical 1 + 65*N packed step format.
pub const MAX_PACKED_STEPS: usize = 8;
/// Fixed byte size per packed step record.
pub const PACKED_STEP_BYTES: usize = 65;

/// FlashArbHL Step.kind constants (backwards-compatible with execute / executeFlash).
pub const STEP_KIND_V2: u8 = 0;
pub const STEP_KIND_V3: u8 = 1;
pub const STEP_KIND_ALGEBRA_V3: u8 = 2;
pub const STEP_KIND_SOLIDLY: u8 = 3;
pub const STEP_KIND_ERC4626: u8 = 4;
pub const STEP_KIND_CORE_WRITER: u8 = 5;
/// Kind 6: Hip1Bridge if tokenIn == tokenOut, else CustomPMM (0xB9fA / 0xeD2E / generic ILadderPool.swapExactIn).
pub const STEP_KIND_CUSTOM_PMM: u8 = 6;
/// Kind 7: Legacy Quoted LadderPool if pool is 0xeD2E / 0xB9fA, else ValantisSTEX.
pub const STEP_KIND_VALANTIS_STEX: u8 = 7;
/// Kind 8: Legacy WooPP if pool is 0x5520..., else BalancerV3 (direct Vault 0xbA13... unlock).
pub const STEP_KIND_BALANCER_V3: u8 = 8;
/// Kind 9: Explicit WooPP alias (any pool address).
pub const STEP_KIND_WOOFI_EXPLICIT: u8 = 9;

/// Canonical packed step kind enum matching FlashLiquidatorHL & FlashArbHL.executeSwapAndSpotSend byte-for-byte.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackedStepKind {
    /// 0 = UniV2 / HyperSwap V2
    UniV2 = 0,
    /// 1 = UniV3 / CL (HyperSwap/PRJX/Hybra/Kitten/Ramses/Laminar/Gliquid/Nest/PancakeV3)
    UniV3 = 1,
    /// 2 = AlgebraV3
    AlgebraV3 = 2,
    /// 3 = Solidly (volatile if (flags & 0x02) == 0, stable if (flags & 0x02) != 0)
    Solidly = 3,
    /// 4 = ERC4626 (redeem if (flags & 0x01) == 0, deposit if (flags & 0x01) != 0)
    Erc4626 = 4,
    /// 5 = WOOFi (IWooPP.swap)
    WooFi = 5,
    /// 6 = CustomPMM (0xB9fA / 0xeD2E / generic ILadderPool.swapExactIn)
    CustomPmm = 6,
    /// 7 = ValantisSTEX (ISovereignPool.swap)
    ValantisStex = 7,
    /// 8 = BalancerV3 (direct Vault 0xbA13... unlock)
    BalancerV3 = 8,
}

impl PackedStepKind {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::UniV2),
            1 => Some(Self::UniV3),
            2 => Some(Self::AlgebraV3),
            3 => Some(Self::Solidly),
            4 => Some(Self::Erc4626),
            5 => Some(Self::WooFi),
            6 => Some(Self::CustomPmm),
            7 => Some(Self::ValantisStex),
            8 => Some(Self::BalancerV3),
            _ => None,
        }
    }
}

/// Bitmask flags inside byte [61] of each 65-byte packed step record.
pub const PACKED_FLAG_ZERO_FOR_ONE: u8 = 0x01;
pub const PACKED_FLAG_ERC4626_DEPOSIT: u8 = 0x01;
pub const PACKED_FLAG_SOLIDLY_STABLE: u8 = 0x02;

/// Single swap step in the shared canonical 1 + 65*N packed format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackedSwapStep {
    pub kind: PackedStepKind,
    pub pool: Address,
    pub token_in: Address,
    pub token_out: Address,
    pub zero_for_one: bool,
    pub is_stable: bool,
    pub fee_ppm: u32,
}

impl PackedSwapStep {
    pub fn flags(&self) -> u8 {
        let mut f = 0u8;
        if self.zero_for_one {
            f |= PACKED_FLAG_ZERO_FOR_ONE;
        }
        if self.is_stable {
            f |= PACKED_FLAG_SOLIDLY_STABLE;
        }
        f
    }

    pub fn v3(pool: Address, token_in: Address, token_out: Address, zero_for_one: bool, fee_ppm: u32) -> Self {
        Self { kind: PackedStepKind::UniV3, pool, token_in, token_out, zero_for_one, is_stable: false, fee_ppm }
    }

    pub fn algebra(pool: Address, token_in: Address, token_out: Address, zero_for_one: bool, fee_ppm: u32) -> Self {
        Self { kind: PackedStepKind::AlgebraV3, pool, token_in, token_out, zero_for_one, is_stable: false, fee_ppm }
    }

    pub fn v2(pool: Address, token_in: Address, token_out: Address, zero_for_one: bool, fee_ppm: u32) -> Self {
        Self { kind: PackedStepKind::UniV2, pool, token_in, token_out, zero_for_one, is_stable: false, fee_ppm }
    }

    pub fn solidly(pool: Address, token_in: Address, token_out: Address, zero_for_one: bool, is_stable: bool, fee_ppm: u32) -> Self {
        Self { kind: PackedStepKind::Solidly, pool, token_in, token_out, zero_for_one, is_stable, fee_ppm }
    }

    pub fn erc4626_redeem(vault: Address, share_token: Address, asset_token: Address) -> Self {
        Self { kind: PackedStepKind::Erc4626, pool: vault, token_in: share_token, token_out: asset_token, zero_for_one: false, is_stable: false, fee_ppm: 0 }
    }

    pub fn erc4626_deposit(vault: Address, asset_token: Address, share_token: Address) -> Self {
        Self { kind: PackedStepKind::Erc4626, pool: vault, token_in: asset_token, token_out: share_token, zero_for_one: true, is_stable: false, fee_ppm: 0 }
    }

    pub fn custom_pmm(pool: Address, token_in: Address, token_out: Address) -> Self {
        Self { kind: PackedStepKind::CustomPmm, pool, token_in, token_out, zero_for_one: true, is_stable: false, fee_ppm: 0 }
    }

    pub fn woofi(pool: Address, token_in: Address, token_out: Address) -> Self {
        Self { kind: PackedStepKind::WooFi, pool, token_in, token_out, zero_for_one: true, is_stable: false, fee_ppm: 0 }
    }

    pub fn valantis_stex(pool: Address, token_in: Address, token_out: Address, zero_for_one: bool) -> Self {
        Self { kind: PackedStepKind::ValantisStex, pool, token_in, token_out, zero_for_one, is_stable: false, fee_ppm: 0 }
    }

    pub fn balancer_v3(pool: Address, token_in: Address, token_out: Address) -> Self {
        Self { kind: PackedStepKind::BalancerV3, pool, token_in, token_out, zero_for_one: true, is_stable: false, fee_ppm: 0 }
    }
}

/// Encode steps into the canonical 1 + 65*N packed format:
/// - empty slice => empty Bytes (valid no-op when collateral == debt)
/// - 1..=8 steps => [numSteps: u8] followed by N * 65-byte records:
///   [kind: u8][pool: 20B][tokenIn: 20B][tokenOut: 20B][flags: u8][fee: 3B BE]
pub fn encode_packed_steps(steps: &[PackedSwapStep]) -> Result<Bytes, String> {
    if steps.is_empty() {
        return Ok(Bytes::new());
    }
    if steps.len() > MAX_PACKED_STEPS {
        return Err(format!("too many packed steps: {} > {MAX_PACKED_STEPS}", steps.len()));
    }
    let mut out = Vec::with_capacity(1 + steps.len() * PACKED_STEP_BYTES);
    out.push(steps.len() as u8);
    for s in steps {
        if s.fee_ppm > 0x00FF_FFFF {
            return Err(format!("packed step fee exceeds uint24: {}", s.fee_ppm));
        }
        out.push(s.kind as u8);
        out.extend_from_slice(s.pool.as_slice());
        out.extend_from_slice(s.token_in.as_slice());
        out.extend_from_slice(s.token_out.as_slice());
        out.push(s.flags());
        let fee_be = s.fee_ppm.to_be_bytes();
        out.extend_from_slice(&fee_be[1..4]); // 3-byte big-endian uint24
    }
    debug_assert_eq!(out.len(), 1 + steps.len() * PACKED_STEP_BYTES);
    Ok(Bytes::from(out))
}

/// Decode canonical 1 + 65*N packed swap steps back into `Vec<PackedSwapStep>`.
pub fn decode_packed_steps(raw: &[u8]) -> Result<Vec<PackedSwapStep>, String> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let n = raw[0] as usize;
    if n == 0 || n > MAX_PACKED_STEPS {
        return Err(format!("invalid packed step count: {n}"));
    }
    let expected = 1 + n * PACKED_STEP_BYTES;
    if raw.len() != expected {
        return Err(format!("invalid packed steps length: {} != {expected}", raw.len()));
    }
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let off = 1 + i * PACKED_STEP_BYTES;
        let kind = PackedStepKind::from_u8(raw[off])
            .ok_or_else(|| format!("unknown packed step kind: {}", raw[off]))?;
        let pool = Address::from_slice(&raw[off + 1..off + 21]);
        let token_in = Address::from_slice(&raw[off + 21..off + 41]);
        let token_out = Address::from_slice(&raw[off + 41..off + 61]);
        let flags = raw[off + 61];
        let fee_ppm = u32::from_be_bytes([0, raw[off + 62], raw[off + 63], raw[off + 64]]);
        out.push(PackedSwapStep {
            kind,
            pool,
            token_in,
            token_out,
            zero_for_one: (flags & PACKED_FLAG_ZERO_FOR_ONE) != 0,
            is_stable: (flags & PACKED_FLAG_SOLIDLY_STABLE) != 0,
            fee_ppm,
        });
    }
    Ok(out)
}

sol! {
    struct StepABI {
        uint8 kind;
        address pool;
        address tokenIn;
        address tokenOut;
        bool zeroForOne;
        uint24 fee;
        uint256 amountOverride;
        bytes extra;
    }

    struct L1GuardABI {
        bool enabled;
        uint64 maxStalenessBlocks;
        uint64 minExpectedL1Block;
        uint32 spotAssetId;
        uint64 minSpotRaw;
        uint64 maxSpotRaw;
        uint32 oracleAssetId;
        uint64 minOracleRaw;
        uint64 maxOracleRaw;
        uint32 bboAssetId;
        uint64 minBboBidRaw;
        uint64 maxBboAskRaw;
    }

    function execute(
        address token,
        uint256 amountIn,
        uint256 minProfit,
        L1GuardABI l1Guard,
        StepABI[] steps
    ) external;

    function executeFlash(
        uint8 flashSource,
        address flashLender,
        address token,
        uint256 amountIn,
        uint256 minProfit,
        L1GuardABI l1Guard,
        StepABI[] steps
    ) external;

    function executeCoreWriter(
        L1GuardABI l1Guard,
        bytes[] rawActions
    ) external;

    /// Atomic HyperEVM DEX swap(s) + CoreWriter (0x3333...3333) action=6 (SpotSend) in one tx.
    function executeSwapAndSpotSend(
        bytes packedSteps,
        address tokenIn,
        uint256 amountIn,
        address l1Destination,
        uint64 hlTokenId,
        uint64 spotSendWei
    ) external returns (uint256 amountOut);

    function rescue(address token, address to, uint256 amount) external;

    error NotOwner();
    error Reentrant();
    error BadRoute();
    error BadStep(uint256 index);
    error BadCaller();
    error InsufficientProfit(uint256 finalBalance, uint256 required);
    error TransferFailed();
    error L1Stale(uint64 currentBlock, uint64 maxStaleness);
    error L1PriceOutOfRange(uint64 spotPx, uint64 minPx, uint64 maxPx);
    error L1OracleOutOfRange(uint64 oraclePx, uint64 minPx, uint64 maxPx);
    error L1BboOutOfRange(uint64 bidPx, uint64 askPx, uint64 minBid, uint64 maxAsk);
    error BadSystemAddress(address target);
    error CoreWriterFailed();
    error UnknownKind(uint8 kind);
    error UnknownFlashSource(uint8 source);
    function onMorphoFlashLoan(uint256 assets, bytes data) external;
    function executeOperation(address asset, uint256 amount, uint256 premium, address initiator, bytes params) external returns (bool);
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes data) external;
    function hyperswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes data) external;
    function pancakeV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes data) external;
    function algebraSwapCallback(int256 amount0Delta, int256 amount1Delta, bytes data) external;
    function uniswapV2Call(address sender, uint256 amount0, uint256 amount1, bytes data) external;
}

/// Encode FlashArbHL.executeSwapAndSpotSend(...) calldata.
pub fn encode_execute_swap_and_spot_send(
    steps: &[PackedSwapStep],
    token_in: Address,
    amount_in: U256,
    l1_destination: Address,
    hl_token_id: u64,
    spot_send_wei: u64,
) -> Result<Bytes, String> {
    let packed = encode_packed_steps(steps)?;
    let call = executeSwapAndSpotSendCall {
        packedSteps: packed,
        tokenIn: token_in,
        amountIn: amount_in,
        l1Destination: l1_destination,
        hlTokenId: hl_token_id,
        spotSendWei: spot_send_wei,
    };
    Ok(Bytes::from(call.abi_encode()))
}

/// Full L1Read guard configuration across all 4 HyperEVM L1Read precompiles.
#[derive(Clone, Copy, Debug, Default)]
pub struct FullL1Guard {
    pub enabled: bool,
    pub max_staleness_blocks: u64,
    pub min_expected_l1_block: u64,
    pub spot_asset_id: u32,
    pub min_spot_raw: u64,
    pub max_spot_raw: u64,
    pub oracle_asset_id: u32,
    pub min_oracle_raw: u64,
    pub max_oracle_raw: u64,
    pub bbo_asset_id: u32,
    pub min_bbo_bid_raw: u64,
    pub max_bbo_ask_raw: u64,
}

impl From<FullL1Guard> for L1GuardABI {
    fn from(g: FullL1Guard) -> Self {
        Self {
            enabled: g.enabled,
            maxStalenessBlocks: g.max_staleness_blocks,
            minExpectedL1Block: g.min_expected_l1_block,
            spotAssetId: g.spot_asset_id,
            minSpotRaw: g.min_spot_raw,
            maxSpotRaw: g.max_spot_raw,
            oracleAssetId: g.oracle_asset_id,
            minOracleRaw: g.min_oracle_raw,
            maxOracleRaw: g.max_oracle_raw,
            bboAssetId: g.bbo_asset_id,
            minBboBidRaw: g.min_bbo_bid_raw,
            maxBboAskRaw: g.max_bbo_ask_raw,
        }
    }
}

/// Encode a complete execute() calldata with backward-compatible simple L1 guard params.
pub fn encode_execute(
    token: Address,
    amount_in: U256,
    min_profit: U256,
    l1_guard_enabled: bool,
    max_staleness: u64,
    min_spot: u64,
    max_spot: u64,
    steps: &[(u8, Address, Address, Address, bool, u32, U256, Vec<u8>)],
) -> Bytes {
    let guard = FullL1Guard {
        enabled: l1_guard_enabled,
        max_staleness_blocks: max_staleness,
        spot_asset_id: 107,
        min_spot_raw: min_spot,
        max_spot_raw: max_spot,
        ..FullL1Guard::default()
    };
    encode_execute_guarded(token, amount_in, min_profit, guard, steps)
}

/// Encode execute() calldata with full L1Read (0x0807 oracle, 0x0808 spot, 0x0809 block, 0x080e BBO) guards.
pub fn encode_execute_guarded(
    token: Address,
    amount_in: U256,
    min_profit: U256,
    guard: FullL1Guard,
    steps: &[(u8, Address, Address, Address, bool, u32, U256, Vec<u8>)],
) -> Bytes {
    assert!(steps.len() <= MAX_STEPS_PER_TX, "too many steps");
    let abi_steps: Vec<StepABI> = steps.iter().map(|s| StepABI {
        kind: s.0,
        pool: s.1,
        tokenIn: s.2,
        tokenOut: s.3,
        zeroForOne: s.4,
        fee: alloy_primitives::aliases::U24::from(s.5),
        amountOverride: s.6,
        extra: s.7.clone().into(),
    }).collect();
    let call = executeCall {
        token,
        amountIn: amount_in,
        minProfit: min_profit,
        l1Guard: guard.into(),
        steps: abi_steps,
    };
    Bytes::from(call.abi_encode())
}

/// Encode executeCoreWriter() calldata for batched HIP-3 perp orders & USD class transfers with L1Read guards.
pub fn encode_execute_core_writer(guard: FullL1Guard, raw_actions: &[Vec<u8>]) -> Bytes {
    assert!(!raw_actions.is_empty() && raw_actions.len() <= MAX_STEPS_PER_TX);
    let call = executeCoreWriterCall {
        l1Guard: guard.into(),
        rawActions: raw_actions.iter().map(|a| Bytes::from(a.clone())).collect(),
    };
    Bytes::from(call.abi_encode())
}

pub fn encode_rescue(token: Address, to: Address, amount: U256) -> Bytes {
    let call = rescueCall { token, to, amount };
    Bytes::from(call.abi_encode())
}

/// Gas estimate per step kind.
pub fn step_gas(kind: VenueKind) -> u32 {
    match kind {
        VenueKind::Quoted => 170_000,
        VenueKind::UniV2 => 100_000,
        VenueKind::UniV3 => 140_000,
        VenueKind::AlgebraV3 => 145_000,
        VenueKind::Solidly => 110_000,
        VenueKind::Erc4626 => 90_000,
        VenueKind::HyperCoreSpot => 200_000,
        VenueKind::HyperCorePerp => 200_000,
        VenueKind::Hip2Hyperliquidity => 180_000,
        VenueKind::Hip3Perp => 210_000,
        VenueKind::Hip4Outcome => 220_000,
    }
}

/// Gas estimate per packed step kind (for FlashLiquidatorHL / executeSwapAndSpotSend).
pub const fn packed_step_gas(kind: PackedStepKind) -> u32 {
    match kind {
        PackedStepKind::UniV2 => 95_000,
        PackedStepKind::UniV3 => 120_000,
        PackedStepKind::AlgebraV3 => 130_000,
        PackedStepKind::Solidly => 105_000,
        PackedStepKind::Erc4626 => 85_000,
        PackedStepKind::WooFi => 150_000,
        PackedStepKind::CustomPmm => 155_000,
        PackedStepKind::ValantisStex => 165_000,
        PackedStepKind::BalancerV3 => 185_000,
    }
}

/// Verified HyperEVM (chain 999) Morpho Blue singleton (0 bps flash loan).
pub const MORPHO_BLUE_ADDR: Address = alloy_primitives::address!("0x68e37dE8d93d3496ae143F2E900490f6280C57cD");
/// Verified HyperEVM (chain 999) HyperLend Aave V3 Pool (4 bps flashLoanSimple).
pub const HYPERLEND_POOL_ADDR: Address = alloy_primitives::address!("0x00A89d7a5A02160f20150EbEA7a2b5E4879A1A8b");
/// HyperLend Aave V3 flashLoanSimple premium in bps (verified live on chain 999).
pub const HYPERLEND_FEE_BPS: u64 = 4;

/// Multi-source flash-loan funding mode for FlashArbHL.executeFlash().
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlashSource {
    SelfFunded = 0,
    MorphoBlue = 1,
    HyperLend = 2,
    CallbackV3 = 3,
    CallbackV2 = 4,
}

impl FlashSource {
    pub const fn label(self) -> &'static str {
        match self {
            Self::SelfFunded => "self",
            Self::MorphoBlue => "morpho_0bps",
            Self::HyperLend => "hyperlend_4bps",
            Self::CallbackV3 => "callback_v3_0bps",
            Self::CallbackV2 => "callback_v2_0bps",
        }
    }

    pub const fn default_lender(self) -> Address {
        match self {
            Self::MorphoBlue => MORPHO_BLUE_ADDR,
            Self::HyperLend => HYPERLEND_POOL_ADDR,
            _ => Address::ZERO,
        }
    }
}

/// Live available flash-loan liquidity for a single token on HyperEVM (zero-alloc, Copy).
#[derive(Clone, Copy, Debug, Default)]
pub struct FlashLiquidity {
    pub morpho_available: U256,
    pub hyperlend_available: U256,
}

/// Zero-alloc optimal flash-loan source selector.
pub fn select_flash_source(
    first_step_kind: VenueKind,
    step_count: usize,
    is_pure_evm_cycle: bool,
    amount_in: U256,
    liq: FlashLiquidity,
) -> FlashSource {
    if is_pure_evm_cycle && step_count >= 2 {
        match first_step_kind {
            VenueKind::UniV3 | VenueKind::AlgebraV3 => return FlashSource::CallbackV3,
            VenueKind::UniV2 => return FlashSource::CallbackV2,
            _ => {}
        }
    }
    if liq.morpho_available >= amount_in && !amount_in.is_zero() {
        return FlashSource::MorphoBlue;
    }
    if liq.hyperlend_available >= amount_in && !amount_in.is_zero() {
        return FlashSource::HyperLend;
    }
    FlashSource::SelfFunded
}

/// Exact flash-loan fee in input-token wei (rounds up like Aave V3 / HyperLend).
pub fn flash_fee_wei(source: FlashSource, amount_in: U256) -> U256 {
    match source {
        FlashSource::HyperLend => {
            if amount_in.is_zero() {
                U256::ZERO
            } else {
                (amount_in * U256::from(HYPERLEND_FEE_BPS) + U256::from(9_999u64)) / U256::from(10_000u64)
            }
        }
        _ => U256::ZERO,
    }
}

/// Extra gas overhead for the chosen flash-loan funding path.
pub const fn flash_gas_overhead(source: FlashSource) -> u32 {
    match source {
        FlashSource::SelfFunded => 0,
        FlashSource::CallbackV3 => 15_000,
        FlashSource::CallbackV2 => 20_000,
        FlashSource::MorphoBlue => 55_000,
        FlashSource::HyperLend => 120_000,
    }
}

/// Encode FlashArbHL.executeFlash() calldata.
pub fn encode_execute_flash(
    source: FlashSource,
    lender: Address,
    token: Address,
    amount_in: U256,
    min_profit: U256,
    guard: FullL1Guard,
    steps: &[(u8, Address, Address, Address, bool, u32, U256, Vec<u8>)],
) -> Bytes {
    assert!(!steps.is_empty() && steps.len() <= MAX_STEPS_PER_TX, "bad step count");
    let abi_steps: Vec<StepABI> = steps.iter().map(|s| StepABI {
        kind: s.0,
        pool: s.1,
        tokenIn: s.2,
        tokenOut: s.3,
        zeroForOne: s.4,
        fee: alloy_primitives::aliases::U24::from(s.5),
        amountOverride: s.6,
        extra: s.7.clone().into(),
    }).collect();
    let call = executeFlashCall {
        flashSource: source as u8,
        flashLender: lender,
        token,
        amountIn: amount_in,
        minProfit: min_profit,
        l1Guard: guard.into(),
        steps: abi_steps,
    };
    Bytes::from(call.abi_encode())
}

/// Base gas overhead (contract dispatch + L1Read + profit check).
pub const BASE_GAS: u64 = 80_000;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::addrs;

    #[test]
    fn encode_execute_roundtrip() {
        let steps = vec![
            (0u8, Address::ZERO, Address::ZERO, Address::ZERO, true, 3000u32, U256::ZERO, vec![]),
        ];
        let cd = encode_execute(Address::ZERO, U256::from(1000u64), U256::from(1u64), false, 0, 0, 0, &steps);
        assert!(cd.len() > 64);
    }

    #[test]
    fn packed_steps_canonical_layout_and_roundtrip() {
        // Empty => empty bytes (no-op)
        let empty = encode_packed_steps(&[]).unwrap();
        assert!(empty.is_empty());
        assert_eq!(decode_packed_steps(&empty).unwrap().len(), 0);

        // Multi-venue steps covering V3, ERC4626 redeem, Solidly stable, CustomPMM, ValantisSTEX, BalancerV3
        let steps = vec![
            PackedSwapStep::erc4626_redeem(Address::with_last_byte(0x11), Address::with_last_byte(0x12), addrs::WHYPE),
            PackedSwapStep::v3(Address::with_last_byte(0x21), addrs::WHYPE, addrs::USDC, true, 500),
            PackedSwapStep::solidly(Address::with_last_byte(0x31), addrs::USDC, addrs::USDT0, true, true, 200),
            PackedSwapStep::custom_pmm(crate::venues::oracle::HYPE_USDT, addrs::USDT0, addrs::WHYPE),
            PackedSwapStep::valantis_stex(Address::with_last_byte(0x71), addrs::WHYPE, addrs::UETH, false),
            PackedSwapStep::balancer_v3(Address::with_last_byte(0x81), addrs::UETH, addrs::USDC),
        ];
        let raw = encode_packed_steps(&steps).unwrap();
        assert_eq!(raw.len(), 1 + 6 * 65);
        assert_eq!(raw[0], 6);
        // Verify exact offsets of step 2 (Solidly stable, flags = 0x03, fee = 200 = 0x0000c8)
        let off2 = 1 + 2 * 65;
        assert_eq!(raw[off2], PackedStepKind::Solidly as u8);
        assert_eq!(raw[off2 + 61], PACKED_FLAG_ZERO_FOR_ONE | PACKED_FLAG_SOLIDLY_STABLE);
        assert_eq!(&raw[off2 + 62..off2 + 65], &[0x00, 0x00, 0xc8]);

        let decoded = decode_packed_steps(&raw).unwrap();
        assert_eq!(decoded, steps);

        // Reject > 8 steps
        let nine = vec![steps[0]; 9];
        assert!(encode_packed_steps(&nine).is_err());
    }

    #[test]
    fn execute_swap_and_spot_send_calldata_roundtrip() {
        let steps = vec![
            PackedSwapStep::custom_pmm(crate::venues::oracle::HYPE_USDC, addrs::USDC, addrs::WHYPE),
        ];
        let l1_dest = Address::with_last_byte(0xAB);
        let cd = encode_execute_swap_and_spot_send(
            &steps,
            addrs::USDC,
            U256::from(500_000_000u64),
            l1_dest,
            150,
            10_000_000_000u64,
        )
        .unwrap();
        assert_eq!(&cd[..4], &executeSwapAndSpotSendCall::SELECTOR);
        let dec = executeSwapAndSpotSendCall::abi_decode(&cd).unwrap();
        assert_eq!(dec.tokenIn, addrs::USDC);
        assert_eq!(dec.amountIn, U256::from(500_000_000u64));
        assert_eq!(dec.l1Destination, l1_dest);
        assert_eq!(dec.hlTokenId, 150);
        assert_eq!(dec.spotSendWei, 10_000_000_000u64);
        assert_eq!(decode_packed_steps(&dec.packedSteps).unwrap(), steps);
    }

    #[test]
    fn flash_source_selection_and_fee() {
        let liq = FlashLiquidity {
            morpho_available: U256::from(1000u64),
            hyperlend_available: U256::from(5000u64),
        };
        assert_eq!(select_flash_source(VenueKind::UniV3, 2, true, U256::from(500u64), liq), FlashSource::CallbackV3);
        assert_eq!(select_flash_source(VenueKind::AlgebraV3, 2, true, U256::from(500u64), liq), FlashSource::CallbackV3);
        assert_eq!(select_flash_source(VenueKind::UniV2, 2, true, U256::from(500u64), liq), FlashSource::CallbackV2);
        assert_eq!(select_flash_source(VenueKind::Erc4626, 2, false, U256::from(800u64), liq), FlashSource::MorphoBlue);
        assert_eq!(select_flash_source(VenueKind::Erc4626, 2, false, U256::from(2000u64), liq), FlashSource::HyperLend);
        assert_eq!(select_flash_source(VenueKind::Erc4626, 2, false, U256::from(9000u64), liq), FlashSource::SelfFunded);
        assert_eq!(flash_fee_wei(FlashSource::MorphoBlue, U256::from(10_000u64)), U256::ZERO);
        assert_eq!(flash_fee_wei(FlashSource::HyperLend, U256::from(10_000u64)), U256::from(4u64));
        let steps = vec![
            (1u8, Address::ZERO, Address::ZERO, Address::ZERO, true, 500u32, U256::ZERO, vec![]),
            (1u8, Address::ZERO, Address::ZERO, Address::ZERO, false, 500u32, U256::ZERO, vec![]),
        ];
        let cd = encode_execute_flash(FlashSource::MorphoBlue, MORPHO_BLUE_ADDR, Address::ZERO, U256::from(1000u64), U256::from(1u64), FullL1Guard::default(), &steps);
        assert!(cd.len() > 128);
    }

    #[test]
    fn encode_hip3_core_writer_batch() {
        let guard = FullL1Guard {
            enabled: true,
            oracle_asset_id: 110_000,
            min_oracle_raw: 340_000_000,
            max_oracle_raw: 350_000_000,
            bbo_asset_id: 110_000,
            min_bbo_bid_raw: 344_000_000,
            max_bbo_ask_raw: 346_000_000,
            ..FullL1Guard::default()
        };
        let xfer = crate::venues::hip3::encode_corewriter_usd_class_transfer(1_000_000_000, true).to_vec();
        let ord = crate::venues::hip3::encode_corewriter_limit_order(110_000, true, 345_600_000, 1_000_000, false, 1, 42).to_vec();
        let cd = encode_execute_core_writer(guard, &[xfer, ord]);
        assert!(cd.len() > 256);
    }
}
