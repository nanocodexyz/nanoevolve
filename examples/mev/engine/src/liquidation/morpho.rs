//! Morpho Blue liquidation math, dynamic market discovery (up to 64 markets / 2048 positions),
//! high-debt market prioritization, and FlashLiquidator calldata encoding.
//!
//! Morpho Blue natively supports flash-liquidations via `IMorpho.liquidate(..., callbackData)`
//! which transfers seized collateral to the liquidator BEFORE pulling `repaidAssets` in
//! `onMorphoLiquidate` — zero flashloan fee and minimal gas.

use crate::types::SwapStep;
use crate::venues::encode::{MAX_BID_BPS, MarketParams, Step, executeMorphoLiquidationCall, to_abi_step};
use alloy_primitives::{Address, B256, Bytes, U256, address, b256, keccak256};
use alloy_sol_types::{SolCall, SolValue};

/// Canonical Morpho Blue singleton on Ethereum mainnet.
pub const MORPHO_BLUE: Address = address!("BBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb");
/// Morpho Blue AdaptiveCurveIRM on Ethereum mainnet.
pub const MORPHO_ADAPTIVE_IRM: Address = address!("870aC11D48B15DB9a138Cf899d20F13F79Ba00BC");

/// IMorpho.market(bytes32) selector (0x5c60e39a).
pub const SEL_MARKET: [u8; 4] = [0x5c, 0x60, 0xe3, 0x9a];
/// IMorpho.position(bytes32,address) selector (0x93c52062).
pub const SEL_POSITION: [u8; 4] = [0x93, 0xc5, 0x20, 0x62];
/// IMorpho.idToMarketParams(bytes32) selector (0x2c3c9157).
pub const SEL_ID_TO_MARKET_PARAMS: [u8; 4] = [0x2c, 0x3c, 0x91, 0x57];
/// IOracle.price() selector (0xa035b1fe).
pub const SEL_ORACLE_PRICE: [u8; 4] = [0xa0, 0x35, 0xb1, 0xfe];

/// CreateMarket(bytes32 indexed id, (address,address,address,address,uint256) marketParams) topic0.
pub const TOPIC_CREATE_MARKET: B256 = b256!("ac4b2400f169220b0c0afdde7a0b32e775ba727ea1cb30b35f935cdaab8683ac");
/// Borrow(bytes32,address,address,address,uint256,uint256) event topic0.
pub const TOPIC_BORROW: B256 = b256!("570954540bed6b1304a87dfe815a5eda4a648f7097a16240dcd85c9b5fd42a43");
/// Repay(bytes32,address,address,uint256,uint256) event topic0.
pub const TOPIC_REPAY: B256 = b256!("52acb05cebbd3cd39715469f22afbf5a17496295ef3bc9bb5944056c63ccaa09");
/// Liquidate(bytes32,address,address,uint256,uint256,uint256,uint256,uint256) event topic0.
pub const TOPIC_LIQUIDATE: B256 = b256!("a4946ede45d0c6f06a0f5ce92c9ad3b4751452d2fe0e25010783bcab57a67e41");
/// SupplyCollateral(bytes32,address,address,uint256) event topic0.
pub const TOPIC_SUPPLY_COLLATERAL: B256 = b256!("a3b9472a1399e17e123f3c2e6586c23e504184d504de59cdaa2b375e880c6184");
/// WithdrawCollateral(bytes32,address,address,address,uint256) event topic0.
pub const TOPIC_WITHDRAW_COLLATERAL: B256 = b256!("e80ebd7cc9223d7382aab2e0d1d6155c65651f83d53c8b9b06901d167e321142");

pub const WAD: u128 = 1_000_000_000_000_000_000;
/// Morpho Blue `ORACLE_PRICE_SCALE = 10^36`.
pub const ORACLE_PRICE_SCALE_U128_LO: u128 = 1_000_000_000_000_000_000;
/// Morpho Blue `LIQUIDATION_CURSOR = 0.3e18`.
pub const LIF_CURSOR_WAD: u128 = 300_000_000_000_000_000;
/// Morpho Blue `MAX_LIQUIDATION_INCENTIVE_FACTOR = 1.15e18`.
pub const MAX_LIF_WAD: u128 = 1_150_000_000_000_000_000;

/// One Morpho Blue isolated lending market.
#[derive(Clone, Copy, Debug)]
pub struct MorphoMarket {
    pub id: B256,
    pub loan_token: Address,
    pub collateral_token: Address,
    pub oracle: Address,
    pub irm: Address,
    pub lltv_wad: u128,
    /// Cached on-chain oracle price (scaled by 1e36: loan_token units per 1 collateral_token unit * 1e36).
    pub oracle_price_e36: U256,
    /// Total borrow assets & shares for share->asset conversion.
    pub total_borrow_assets: u128,
    pub total_borrow_shares: u128,
}

impl Default for MorphoMarket {
    fn default() -> Self {
        Self {
            id: B256::ZERO,
            loan_token: Address::ZERO,
            collateral_token: Address::ZERO,
            oracle: Address::ZERO,
            irm: Address::ZERO,
            lltv_wad: 0,
            oracle_price_e36: U256::ZERO,
            total_borrow_assets: 0,
            total_borrow_shares: 0,
        }
    }
}

impl MorphoMarket {
    /// Computes canonical Morpho Blue market ID: `keccak256(abi.encode(MarketParams))`.
    pub fn compute_id(loan_token: Address, collateral_token: Address, oracle: Address, irm: Address, lltv_wad: u128) -> B256 {
        let mp = MarketParams { loanToken: loan_token, collateralToken: collateral_token, oracle, irm, lltv: U256::from(lltv_wad) };
        keccak256(mp.abi_encode())
    }
}

/// Decodes ABI-encoded `IMorpho.idToMarketParams(bytes32)` (or `CreateMarket` log data: 5 words)
/// into a `MorphoMarket` and verifies its canonical market ID.
pub fn decode_id_to_market_params(expected_id: B256, raw: &[u8]) -> Option<MorphoMarket> {
    if raw.len() < 160 {
        return None;
    }
    let loan_token = Address::from_slice(&raw[12..32]);
    let collateral_token = Address::from_slice(&raw[44..64]);
    let oracle = Address::from_slice(&raw[76..96]);
    let irm = Address::from_slice(&raw[108..128]);
    let lltv_wad = U256::from_be_slice(&raw[128..160]).saturating_to::<u128>();
    if loan_token == Address::ZERO || collateral_token == Address::ZERO || lltv_wad == 0 {
        return None;
    }
    let computed = MorphoMarket::compute_id(loan_token, collateral_token, oracle, irm, lltv_wad);
    if !expected_id.is_zero() && computed != expected_id {
        return None;
    }
    Some(MorphoMarket {
        id: computed,
        loan_token,
        collateral_token,
        oracle,
        irm,
        lltv_wad,
        oracle_price_e36: U256::ZERO,
        total_borrow_assets: 0,
        total_borrow_shares: 0,
    })
}

/// Priority score for dynamic market retention (64-market cap).
/// Prioritizes high-debt, high-liquidation markets (WBTC/USDC, cbBTC/USDC, dCOMP/USDC, WBTC/USDT,
/// wstETH/USDC, wstETH/WETH) while ranking dynamically discovered markets by normalized borrow volume.
#[inline]
pub fn market_priority_score(market: &MorphoMarket) -> u128 {
    use super::oracle::{TOKEN_CBBTC, TOKEN_DCOMP, TOKEN_USDC, TOKEN_USDT, TOKEN_WBTC, TOKEN_WETH, TOKEN_WSTETH};
    if market.id.is_zero() || market.loan_token == Address::ZERO {
        return 0;
    }
    let is_tier1_pair = matches!(
        (market.collateral_token, market.loan_token),
        (TOKEN_WBTC, TOKEN_USDC)
            | (TOKEN_CBBTC, TOKEN_USDC)
            | (TOKEN_DCOMP, TOKEN_USDC)
            | (TOKEN_WBTC, TOKEN_USDT)
            | (TOKEN_WSTETH, TOKEN_USDC)
            | (TOKEN_WSTETH, TOKEN_WETH)
            | (TOKEN_WETH, TOKEN_USDC)
            | (TOKEN_CBBTC, TOKEN_USDT)
    );
    // Normalize 6-dec stablecoin debt vs 18-dec token debt into comparable ~USD-scale units.
    let approx_usd = if market.loan_token == TOKEN_USDC || market.loan_token == TOKEN_USDT {
        market.total_borrow_assets / 1_000_000
    } else if market.loan_token == TOKEN_WETH {
        (market.total_borrow_assets / WAD).saturating_mul(3_000)
    } else {
        market.total_borrow_assets / WAD
    };
    let tier_bonus: u128 = if is_tier1_pair { 10_000_000_000 } else { 0 };
    tier_bonus.saturating_add(approx_usd).max(1)
}

/// One watched borrower position inside a Morpho Blue market.
#[derive(Clone, Copy, Debug, Default)]
pub struct MorphoPosition {
    pub market_idx: u16,
    pub borrower: Address,
    pub collateral: u128,
    pub borrow_shares: u128,
    pub active: bool,
}

/// Evaluated profitable Morpho Blue liquidation parameters.
#[derive(Clone, Copy, Debug)]
pub struct MorphoLiqPlan {
    pub market_idx: u16,
    pub borrower: Address,
    pub collateral_token: Address,
    pub loan_token: Address,
    pub seized_assets: U256,
    pub repaid_assets: U256,
    pub repaid_shares: U256,
    pub health_factor_wad: u128,
    pub lif_wad: u128,
}

/// Exact Morpho Blue liquidation incentive factor:
/// `LIF = min(1.15e18, WAD^2 / (WAD - 0.3 * (WAD - lltv)))`.
#[inline]
pub fn liquidation_incentive_factor(lltv_wad: u128) -> u128 {
    let lltv = lltv_wad.min(WAD);
    let penalty_gap = (WAD - lltv).saturating_mul(LIF_CURSOR_WAD) / WAD;
    let denom = WAD.saturating_sub(penalty_gap).max(1);
    let raw = U256::from(WAD).saturating_mul(U256::from(WAD)) / U256::from(denom);
    raw.saturating_to::<u128>().min(MAX_LIF_WAD)
}

/// Converts Morpho Blue borrow shares to borrow assets (rounding up, matching `SharesMathLib.toAssetsUp`).
#[inline]
pub fn borrow_shares_to_assets_up(borrow_shares: u128, total_borrow_assets: u128, total_borrow_shares: u128) -> U256 {
    if borrow_shares == 0 {
        return U256::ZERO;
    }
    const VIRTUAL_SHARES: u128 = 1_000_000;
    const VIRTUAL_ASSETS: u128 = 1;
    let num = U256::from(borrow_shares).saturating_mul(U256::from(total_borrow_assets.saturating_add(VIRTUAL_ASSETS)));
    let den = U256::from(total_borrow_shares.saturating_add(VIRTUAL_SHARES));
    num.saturating_add(den - U256::from(1u64)) / den
}

/// Computes Morpho Blue health factor in WAD (`< WAD` means liquidatable).
pub fn compute_health_factor_wad(collateral: u128, borrow_assets: U256, oracle_price_e36: U256, lltv_wad: u128) -> u128 {
    if borrow_assets.is_zero() {
        return u128::MAX;
    }
    if collateral == 0 || oracle_price_e36.is_zero() || lltv_wad == 0 {
        return 0;
    }
    let scale_e36 = U256::from(ORACLE_PRICE_SCALE_U128_LO) * U256::from(ORACLE_PRICE_SCALE_U128_LO);
    let coll_in_loan = U256::from(collateral).saturating_mul(oracle_price_e36) / scale_e36;
    let max_borrow = coll_in_loan.saturating_mul(U256::from(lltv_wad)) / U256::from(WAD);
    (max_borrow.saturating_mul(U256::from(WAD)) / borrow_assets).saturating_to::<u128>()
}

/// Computes the current Morpho Blue health factor in WAD for a tracked position.
#[inline]
pub fn position_health_factor_wad(market: &MorphoMarket, pos: &MorphoPosition) -> u128 {
    if !pos.active || pos.borrow_shares == 0 {
        return u128::MAX;
    }
    if market.oracle_price_e36.is_zero() || market.lltv_wad == 0 {
        return u128::MAX - 1;
    }
    let borrow_assets = borrow_shares_to_assets_up(pos.borrow_shares, market.total_borrow_assets, market.total_borrow_shares);
    compute_health_factor_wad(pos.collateral, borrow_assets, market.oracle_price_e36, market.lltv_wad)
}

/// Evaluates whether a Morpho Blue position is liquidatable under `oracle_price_e36`.
pub fn evaluate_position(market_idx: u16, market: &MorphoMarket, pos: &MorphoPosition, oracle_price_override: Option<U256>) -> Option<MorphoLiqPlan> {
    if !pos.active || pos.collateral == 0 || pos.borrow_shares == 0 {
        return None;
    }
    let price_e36 = oracle_price_override.unwrap_or(market.oracle_price_e36);
    if price_e36.is_zero() || market.lltv_wad == 0 {
        return None;
    }
    let borrow_assets = borrow_shares_to_assets_up(pos.borrow_shares, market.total_borrow_assets, market.total_borrow_shares);
    if borrow_assets.is_zero() {
        return None;
    }
    let hf_wad = compute_health_factor_wad(pos.collateral, borrow_assets, price_e36, market.lltv_wad);
    if hf_wad >= WAD {
        return None;
    }

    let lif_wad = liquidation_incentive_factor(market.lltv_wad);
    let scale_e36 = U256::from(ORACLE_PRICE_SCALE_U128_LO) * U256::from(ORACLE_PRICE_SCALE_U128_LO);
    let seized_for_full = borrow_assets.saturating_mul(U256::from(lif_wad)).saturating_mul(scale_e36) / (U256::from(WAD).saturating_mul(price_e36));

    let coll_u256 = U256::from(pos.collateral);
    let (seized_assets, repaid_assets, repaid_shares) = if seized_for_full <= coll_u256 {
        (seized_for_full, borrow_assets, U256::from(pos.borrow_shares))
    } else {
        let repaid = coll_u256.saturating_mul(price_e36).saturating_mul(U256::from(WAD)) / (U256::from(lif_wad).saturating_mul(scale_e36));
        if repaid.is_zero() {
            return None;
        }
        (coll_u256, repaid, U256::ZERO)
    };
    if seized_assets.is_zero() || repaid_assets.is_zero() {
        return None;
    }

    Some(MorphoLiqPlan {
        market_idx,
        borrower: pos.borrower,
        collateral_token: market.collateral_token,
        loan_token: market.loan_token,
        seized_assets,
        repaid_assets,
        repaid_shares,
        health_factor_wad: hf_wad,
        lif_wad,
    })
}

/// Encodes `FlashLiquidator.executeMorphoLiquidation(...)` calldata.
pub fn encode_execute_morpho_liquidation(
    market: &MorphoMarket,
    borrower: Address,
    seized_assets: U256,
    repaid_shares: U256,
    min_profit: U256,
    bid_bps: u16,
    swap_steps: &[SwapStep],
    profit_steps: &[SwapStep],
) -> Bytes {
    assert!(bid_bps <= MAX_BID_BPS, "bid_bps above 100%");
    assert!(seized_assets.is_zero() != repaid_shares.is_zero(), "Morpho liquidate requires exactly one of seized_assets or repaid_shares");
    assert!(!swap_steps.is_empty(), "liquidation requires collateral->loan swap steps");

    let mp = MarketParams {
        loanToken: market.loan_token,
        collateralToken: market.collateral_token,
        oracle: market.oracle,
        irm: market.irm,
        lltv: U256::from(market.lltv_wad),
    };
    let abi_swap: Vec<Step> = swap_steps.iter().map(to_abi_step).collect();
    let abi_profit: Vec<Step> = profit_steps.iter().map(to_abi_step).collect();
    let call = executeMorphoLiquidationCall {
        market: mp,
        borrower,
        seizedAssets: seized_assets,
        repaidShares: repaid_shares,
        minProfit: min_profit,
        bidBps: U256::from(bid_bps),
        swapSteps: abi_swap,
        profitSteps: abi_profit,
    };
    Bytes::from(call.abi_encode())
}

/// Canonical high-TVL Ethereum mainnet Morpho Blue markets for default monitoring.
/// Dynamic discovery expands this seed list up to `MAX_MORPHO_MARKETS = 64` live markets.
pub fn mainnet_seed_markets() -> Vec<MorphoMarket> {
    use super::oracle::{TOKEN_CBBTC, TOKEN_DCOMP, TOKEN_EURCV, TOKEN_EUSDE, TOKEN_LBTC, TOKEN_RLUSD, TOKEN_USDC, TOKEN_USDE, TOKEN_USDS, TOKEN_USDT, TOKEN_WBTC, TOKEN_WETH, TOKEN_WSTETH, TOKEN_YFI};
    let configs: &[(Address, Address, Address, Address, u128)] = &[
        (TOKEN_WETH, TOKEN_WSTETH, address!("2a01EB9496094dA03c4E364Def50f5aD1280AD72"), MORPHO_ADAPTIVE_IRM, 945_000_000_000_000_000u128),
        (TOKEN_USDC, TOKEN_WSTETH, address!("48F7E36EB6B826B2dF4B2E630B62Cd25e89E40e2"), MORPHO_ADAPTIVE_IRM, 860_000_000_000_000_000u128),
        (TOKEN_USDC, TOKEN_CBBTC, address!("A6D6950c9F177F1De7f7757FB33539e3Ec60182a"), MORPHO_ADAPTIVE_IRM, 860_000_000_000_000_000u128),
        (TOKEN_USDC, TOKEN_DCOMP, address!("0798dE3DDb22c289A653c020863AaA7ef33C05d7"), MORPHO_ADAPTIVE_IRM, 625_000_000_000_000_000u128),
        (TOKEN_USDC, TOKEN_WBTC, address!("Dddd770BADd886dF3864029e4B377B5F6a2B6b83"), MORPHO_ADAPTIVE_IRM, 860_000_000_000_000_000u128),
        (TOKEN_USDT, TOKEN_WBTC, address!("008bF4B1cDA0cc9f0e882E0697f036667652E1ef"), MORPHO_ADAPTIVE_IRM, 860_000_000_000_000_000u128),
        (TOKEN_EURCV, TOKEN_WBTC, address!("40721232bBd09e15E5Fc6c4F1E20a8465Be6A8E4"), MORPHO_ADAPTIVE_IRM, 860_000_000_000_000_000u128),
        (TOKEN_USDC, TOKEN_YFI, address!("637060c43e0Bf6ab68AB59e7ad72ceE45cE84Ad5"), MORPHO_ADAPTIVE_IRM, 770_000_000_000_000_000u128),
        (TOKEN_USDT, TOKEN_WSTETH, address!("95DB30fAb9A3754e42423000DF27732CB2396992"), MORPHO_ADAPTIVE_IRM, 860_000_000_000_000_000u128),
        (TOKEN_USDC, TOKEN_WETH, address!("0f948cba8231db7898ef36a4212581ad7b1b4580"), MORPHO_ADAPTIVE_IRM, 860_000_000_000_000_000u128),
        (TOKEN_USDT, TOKEN_CBBTC, address!("0e053750dfa4e809e5f7b119832c799c2aa138ac"), MORPHO_ADAPTIVE_IRM, 860_000_000_000_000_000u128),
        (TOKEN_RLUSD, TOKEN_WBTC, address!("f58725eb213161e9054c97f970dc80b2d0327e8d"), MORPHO_ADAPTIVE_IRM, 860_000_000_000_000_000u128),
        (TOKEN_USDE, TOKEN_EUSDE, address!("ae4750d0813b5e37a51f7629beedd72af1f9ca35"), MORPHO_ADAPTIVE_IRM, 915_000_000_000_000_000u128),
        (TOKEN_USDC, TOKEN_LBTC, address!("dcc04ffacd7b49035ccdbbba59a5f955944129db"), MORPHO_ADAPTIVE_IRM, 860_000_000_000_000_000u128),
        (TOKEN_EURCV, TOKEN_CBBTC, address!("ba75fd248bf33d669d4c5adf25d3e32779656e47"), MORPHO_ADAPTIVE_IRM, 860_000_000_000_000_000u128),
        (TOKEN_USDS, TOKEN_CBBTC, address!("a5aeb90f9f122989fe69ae6224ed923a0caf33b4"), MORPHO_ADAPTIVE_IRM, 860_000_000_000_000_000u128),
    ];
    configs
        .iter()
        .map(|&(loan, coll, oracle, irm, lltv)| MorphoMarket {
            id: MorphoMarket::compute_id(loan, coll, oracle, irm, lltv),
            loan_token: loan,
            collateral_token: coll,
            oracle,
            irm,
            lltv_wad: lltv,
            oracle_price_e36: U256::ZERO,
            total_borrow_assets: 0,
            total_borrow_shares: 0,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lif_matches_morpho_blue_spec() {
        let lif_86 = liquidation_incentive_factor(860_000_000_000_000_000);
        assert!(lif_86 > 1_043_800_000_000_000_000 && lif_86 < 1_043_900_000_000_000_000, "lif_86={lif_86}");
        let lif_50 = liquidation_incentive_factor(500_000_000_000_000_000);
        assert_eq!(lif_50, MAX_LIF_WAD);
    }

    #[test]
    fn underwater_morpho_position_evaluates_seized_and_repaid() {
        let mut market = mainnet_seed_markets()[0];
        market.total_borrow_assets = 1_000 * WAD;
        market.total_borrow_shares = 1_000 * WAD;
        let scale_e36 = U256::from(WAD) * U256::from(WAD);
        market.oracle_price_e36 = scale_e36 * U256::from(110u64) / U256::from(100u64);

        let pos = MorphoPosition {
            market_idx: 0,
            borrower: address!("1234567890123456789012345678901234567890"),
            collateral: 10 * WAD,
            borrow_shares: 10_500_000_000_000_000_000,
            active: true,
        };
        let plan = evaluate_position(0, &market, &pos, None).expect("must be liquidatable");
        assert!(plan.health_factor_wad < WAD);
        assert!(plan.seized_assets > U256::ZERO && plan.seized_assets <= U256::from(pos.collateral));
        assert!(plan.repaid_assets > U256::ZERO);
    }

    #[test]
    fn mainnet_seed_markets_match_onchain_ids() {
        let markets = mainnet_seed_markets();
        assert_eq!(markets.len(), 16);
        let expected_ids = [
            b256!("c54d7acf14de29e0e5527cabd7a576506870346a78a11a6762e2cca66322ec41"),
            b256!("b323495f7e4148be5643a4ea4a8221eef163e4bccfdedc2a6f4696baacbc86cc"),
            b256!("64d65c9a2d91c36d56fbc42d69e979335320169b3df63bf92789e2c8883fcc64"),
            b256!("24852d8d7464402ddcd717415e009d42bf7427d6a8893487f83c75ee0f4a0ea6"),
            b256!("3a85e619751152991742810df6ec69ce473daef99e28a64ab2340d7b7ccfee49"),
            b256!("a921ef34e2fc7a27ccc50ae7e4b154e16c9799d3387076c421423ef52ac4df99"),
            b256!("b7a75cabc2e8eadd0bc661340a9e359d9828bed6d5cbbcd64188bca8c01e399e"),
            b256!("973e9dd45799efe8775417bcc420a3ab84a583587b2108985746e2fe201d0c83"),
            b256!("e7e9694b754c4d4f7e21faf7223f6fa71abaeb10296a4c43a54a7977149687d2"),
        ];
        for (i, exp) in expected_ids.iter().enumerate() {
            assert_eq!(markets[i].id, *exp, "market index {i} ID mismatch");
        }
    }

    #[test]
    fn dynamic_market_decode_and_priority_ranking() {
        assert_eq!(
            TOPIC_CREATE_MARKET,
            keccak256("CreateMarket(bytes32,(address,address,address,address,uint256))")
        );
        let seed = mainnet_seed_markets()[4]; // WBTC/USDC 86%
        let mp = MarketParams {
            loanToken: seed.loan_token,
            collateralToken: seed.collateral_token,
            oracle: seed.oracle,
            irm: seed.irm,
            lltv: U256::from(seed.lltv_wad),
        };
        let raw = mp.abi_encode();
        let decoded = decode_id_to_market_params(seed.id, &raw).expect("decodes MarketParams");
        assert_eq!(decoded.id, seed.id);
        assert_eq!(decoded.loan_token, seed.loan_token);
        assert_eq!(decoded.collateral_token, seed.collateral_token);

        // High-debt priority market outranks an unknown small-debt market.
        let mut high = seed;
        high.total_borrow_assets = 50_000_000 * 1_000_000; // $50M USDC
        let low = MorphoMarket {
            id: B256::repeat_byte(0x99),
            loan_token: address!("1111111111111111111111111111111111111111"),
            collateral_token: address!("2222222222222222222222222222222222222222"),
            oracle: Address::ZERO,
            irm: MORPHO_ADAPTIVE_IRM,
            lltv_wad: 770_000_000_000_000_000,
            oracle_price_e36: U256::ZERO,
            total_borrow_assets: 100 * WAD,
            total_borrow_shares: 100 * WAD,
        };
        assert!(market_priority_score(&high) > market_priority_score(&low));
    }
}
