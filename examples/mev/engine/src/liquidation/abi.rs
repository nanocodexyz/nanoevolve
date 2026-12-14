//! Shared ABI & enum contract for FlashLiquidator V2 across all Ethereum liquidation verticals.
//!
//! Matches the cross-worker ABI specification:
//! - Step kinds (uint8): 0=UniV2, 1=UniV3, 2=UniV4, 3=CurveStable, 4=CurveCrypto, 5=BalancerV2,
//!   6=Erc4626, 7=LitePsm, 8=RingV2, 9=FluidDex, 10=Ekubo, 11=BalancerV3, 12=MaverickV2.
//! - Step flags bitmask (uint8):
//!   - bit0 (0x01) = zeroForOne
//!   - bit1 (0x02) = FLAG_NATIVE
//!   - bit2 (0x04) = UniV4 batch-continue inside active PoolManager.unlock
//!   - bit3 (0x08) = Split-leg start/continue (explicit amountOverride accumulated)
//! - Flashloan kinds (uint8): 0=MorphoBlue, 1=BalancerV2, 2=UniV4, 3=FlashAuto, 4=BalancerV3.

use crate::types::{FlashSource, SwapStep};
use alloy_primitives::aliases::{I24, U24};
use alloy_sol_types::sol;

// ── Shared Step kind discriminants ──────────────────────────────────────────────────────────
pub const STEP_KIND_UNI_V2: u8 = 0;
pub const STEP_KIND_UNI_V3: u8 = 1;
pub const STEP_KIND_UNI_V4: u8 = 2;
pub const STEP_KIND_CURVE_STABLE: u8 = 3;
pub const STEP_KIND_CURVE_CRYPTO: u8 = 4;
pub const STEP_KIND_BALANCER_V2: u8 = 5;
pub const STEP_KIND_ERC4626: u8 = 6;
pub const STEP_KIND_LITE_PSM: u8 = 7;
pub const STEP_KIND_RING_V2: u8 = 8;
pub const STEP_KIND_FLUID_DEX: u8 = 9;
pub const STEP_KIND_EKUBO: u8 = 10;
pub const STEP_KIND_BALANCER_V3: u8 = 11;
pub const STEP_KIND_MAVERICK_V2: u8 = 12;

// ── Shared Step flags bitmask ───────────────────────────────────────────────────────────────
pub const STEP_FLAG_ZERO_FOR_ONE: u8 = 0x01;
pub const STEP_FLAG_NATIVE: u8 = 0x02;
pub const STEP_FLAG_V4_BATCH_CONTINUE: u8 = 0x04;
pub const STEP_FLAG_SPLIT_LEG: u8 = 0x08;

/// Flashloan provider selector matching FlashLiquidator V2 `uint8 flashKind`.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FlashKind {
    MorphoBlue = 0,
    BalancerV2 = 1,
    UniV4 = 2,
    #[default]
    FlashAuto = 3,
    BalancerV3 = 4,
}

impl From<FlashSource> for FlashKind {
    #[inline]
    fn from(src: FlashSource) -> Self {
        match src as u8 {
            0 => Self::MorphoBlue,
            1 => Self::BalancerV2,
            2 => Self::UniV4,
            3 => Self::FlashAuto,
            4 => Self::BalancerV3,
            _ => Self::FlashAuto,
        }
    }
}

sol! {
    /// Identical 13-field swap step shared by FlashArb and FlashLiquidator.
    #[derive(Debug, PartialEq, Eq)]
    struct Step {
        uint8 kind;
        address pool;
        bytes32 poolId;
        address tokenIn;
        address tokenOut;
        bool zeroForOne;
        uint24 fee;
        int24 tickSpacing;
        address hooks;
        uint8 curveI;
        uint8 curveJ;
        uint8 flags;
        uint256 amountOverride;
    }

    /// 1) Parameterized Aave V3 pool liquidation (Core, Spark, Prime/Lido).
    #[derive(Debug, PartialEq, Eq)]
    function executeAaveV3PoolLiquidation(
        address pool,
        address collateralAsset,
        address debtAsset,
        address user,
        uint256 debtToCover,
        uint8 flashKind,
        Step[] swapSteps,
        Step[] profitSteps,
        uint256 minProfit,
        uint256 coinbaseBid
    ) external;

    /// 2) Aave V2 LendingPool liquidation.
    #[derive(Debug, PartialEq, Eq)]
    function executeAaveV2Liquidation(
        address pool,
        address collateralAsset,
        address debtAsset,
        address user,
        uint256 debtToCover,
        uint8 flashKind,
        Step[] swapSteps,
        Step[] profitSteps,
        uint256 minProfit,
        uint256 coinbaseBid
    ) external;

    /// 3) Fluid Vaults tick/branch liquidation.
    #[derive(Debug, PartialEq, Eq)]
    function executeFluidLiquidation(
        address vault,
        uint256 debtAmt,
        uint256 debtPerColMin,
        address debtToken,
        address colToken,
        bool absorb,
        uint8 flashKind,
        Step[] swapSteps,
        Step[] profitSteps,
        uint256 minProfit,
        uint256 coinbaseBid
    ) external;

    /// 4) Curve Llamalend / crvUSD Controller hard-liquidation.
    #[derive(Debug, PartialEq, Eq)]
    function executeLlamalendLiquidation(
        address controller,
        address user,
        uint256 minX,
        address debtToken,
        address colToken,
        uint256 debtAmt,
        uint8 flashKind,
        Step[] swapSteps,
        Step[] profitSteps,
        uint256 minProfit,
        uint256 coinbaseBid
    ) external;

    /// 5) Euler V2 EVK reverse-Dutch-auction liquidation via EVC.
    #[derive(Debug, PartialEq, Eq)]
    function executeEulerV2Liquidation(
        address evc,
        address liabilityVault,
        address violator,
        address collateralVault,
        uint256 maxRepayShares,
        uint256 minYieldBalance,
        address debtToken,
        address colToken,
        uint256 debtAmt,
        uint8 flashKind,
        Step[] swapSteps,
        Step[] profitSteps,
        uint256 minProfit,
        uint256 coinbaseBid
    ) external;

    /// 6) Sky / MakerDAO Clipper Dutch auction liquidation.
    #[derive(Debug, PartialEq, Eq)]
    function executeSkyClipperLiquidation(
        address clipper,
        uint256 auctionId,
        uint256 amt,
        uint256 maxPrice,
        address gemJoin,
        address daiJoin,
        address colToken,
        address debtToken,
        uint256 debtAmt,
        uint8 flashKind,
        Step[] swapSteps,
        Step[] profitSteps,
        uint256 minProfit,
        uint256 coinbaseBid
    ) external;

    /// 7) Uniswap Protocol Fee Jar / Firepit release arbitrage.
    #[derive(Debug, PartialEq, Eq)]
    function executeFirepitRelease(
        address firepit,
        address tokenJar,
        address uniToken,
        uint256 uniThreshold,
        address[] releaseAssets,
        uint8 flashKind,
        Step[] swapSteps,
        uint256 minProfit,
        uint256 coinbaseBid
    ) external;
}

/// Converts a planner `SwapStep` into the 13-field FlashLiquidator `abi::Step`.
#[inline]
pub fn to_liq_abi_step(s: &SwapStep) -> Step {
    assert!(s.fee < (1 << 24), "fee must fit uint24");
    assert!((-(1 << 23)..(1 << 23)).contains(&s.tick_spacing), "tick spacing must fit int24");
    Step {
        kind: s.kind as u8,
        pool: s.pool,
        poolId: s.pool_id,
        tokenIn: s.token_in,
        tokenOut: s.token_out,
        zeroForOne: s.zero_for_one,
        fee: U24::from(s.fee),
        tickSpacing: I24::try_from(s.tick_spacing).expect("checked above"),
        hooks: s.hooks,
        curveI: s.curve_i,
        curveJ: s.curve_j,
        flags: s.flags,
        amountOverride: s.amount_override,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::keccak256;
    use alloy_sol_types::SolCall;

    const STEP_TUPLE: &str = "(uint8,address,bytes32,address,address,bool,uint24,int24,address,uint8,uint8,uint8,uint256)";

    #[test]
    fn all_seven_new_entrypoint_selectors_match_canonical_solidity_signatures() {
        let cases: &[(&str, [u8; 4], String)] = &[
            (
                "executeAaveV3PoolLiquidation",
                executeAaveV3PoolLiquidationCall::SELECTOR,
                format!("executeAaveV3PoolLiquidation(address,address,address,address,uint256,uint8,{STEP_TUPLE}[],{STEP_TUPLE}[],uint256,uint256)"),
            ),
            (
                "executeAaveV2Liquidation",
                executeAaveV2LiquidationCall::SELECTOR,
                format!("executeAaveV2Liquidation(address,address,address,address,uint256,uint8,{STEP_TUPLE}[],{STEP_TUPLE}[],uint256,uint256)"),
            ),
            (
                "executeFluidLiquidation",
                executeFluidLiquidationCall::SELECTOR,
                format!("executeFluidLiquidation(address,uint256,uint256,address,address,bool,uint8,{STEP_TUPLE}[],{STEP_TUPLE}[],uint256,uint256)"),
            ),
            (
                "executeLlamalendLiquidation",
                executeLlamalendLiquidationCall::SELECTOR,
                format!("executeLlamalendLiquidation(address,address,uint256,address,address,uint256,uint8,{STEP_TUPLE}[],{STEP_TUPLE}[],uint256,uint256)"),
            ),
            (
                "executeEulerV2Liquidation",
                executeEulerV2LiquidationCall::SELECTOR,
                format!("executeEulerV2Liquidation(address,address,address,address,uint256,uint256,address,address,uint256,uint8,{STEP_TUPLE}[],{STEP_TUPLE}[],uint256,uint256)"),
            ),
            (
                "executeSkyClipperLiquidation",
                executeSkyClipperLiquidationCall::SELECTOR,
                format!("executeSkyClipperLiquidation(address,uint256,uint256,uint256,address,address,address,address,uint256,uint8,{STEP_TUPLE}[],{STEP_TUPLE}[],uint256,uint256)"),
            ),
            (
                "executeFirepitRelease",
                executeFirepitReleaseCall::SELECTOR,
                format!("executeFirepitRelease(address,address,address,uint256,address[],uint8,{STEP_TUPLE}[],uint256,uint256)"),
            ),
        ];

        for (name, sel, sig) in cases {
            let expected = keccak256(sig.as_bytes());
            assert_eq!(sel[..], expected[..4], "selector mismatch for {name}: sig={sig}");
        }
    }

    #[test]
    fn flash_kind_discriminants_match_shared_contract() {
        assert_eq!(FlashKind::MorphoBlue as u8, 0);
        assert_eq!(FlashKind::BalancerV2 as u8, 1);
        assert_eq!(FlashKind::UniV4 as u8, 2);
        assert_eq!(FlashKind::FlashAuto as u8, 3);
        assert_eq!(FlashKind::BalancerV3 as u8, 4);
    }
}
