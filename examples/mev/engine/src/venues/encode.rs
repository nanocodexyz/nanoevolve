//! Calldata encoding of a [`PlannedRoute`] for `FlashArb.executeAndBid` (see contracts/src/FlashArb.sol),
//! plus helpers that turn graph edges into executor steps.

use crate::graph::{Edge, PoolGraph};
use crate::limits::{MAX_STEPS_PER_TX, addrs};
use crate::types::{FlashSource, PlannedRoute, PoolData, SwapStep};
use alloy_primitives::{
    Address, B256, Bytes, U256, keccak256,
    aliases::{I24, U24},
};
use alloy_sol_types::{SolCall, SolValue, sol};

/// Step flag bits shared with FlashArb.sol.
pub const FLAG_UNDERLYING: u8 = 1;
pub const FLAG_UINT_INDEX: u8 = 2;
pub const FLAG_NATIVE: u8 = 4;

/// Upper bound of basis points a bid may take.
pub const MAX_BID_BPS: u16 = 10_000;

sol! {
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

    #[derive(Debug, PartialEq, Eq)]
    function executeAndBid(
        uint8 flashSource,
        address token,
        uint256 amountIn,
        uint256 minProfit,
        uint256 bidBps,
        Step[] steps
    ) external;

    #[derive(Debug, PartialEq, Eq)]
    function rescue(address token, address to, uint256 amount) external;

    #[derive(Debug, PartialEq, Eq)]
    struct MarketParams {
        address loanToken;
        address collateralToken;
        address oracle;
        address irm;
        uint256 lltv;
    }

    #[derive(Debug, PartialEq, Eq)]
    function executeMorphoLiquidation(
        MarketParams market,
        address borrower,
        uint256 seizedAssets,
        uint256 repaidShares,
        uint256 minProfit,
        uint256 bidBps,
        Step[] swapSteps,
        Step[] profitSteps
    ) external;

    #[derive(Debug, PartialEq, Eq)]
    function executeAaveV3Liquidation(
        uint8 flashSource,
        address collateralAsset,
        address debtAsset,
        address borrower,
        uint256 debtToCover,
        uint256 minProfit,
        uint256 bidBps,
        Step[] swapSteps,
        Step[] profitSteps
    ) external;

    #[derive(Debug, PartialEq, Eq)]
    function executeCometLiquidation(
        uint8 flashSource,
        address comet,
        address collateralAsset,
        address baseAsset,
        address[] absorbAccounts,
        uint256 baseAmount,
        uint256 minCollateralAmount,
        uint256 minProfit,
        uint256 bidBps,
        Step[] swapSteps,
        Step[] profitSteps
    ) external;

    error NotOwner();
    error BadBid();
    error BadCaller();
    error BadRoute();
    error BadStep(uint256 index);
    error UnknownKind(uint8 kind);
    error Reentrant();
    error V4PoolMismatch();
    error V4Partial();
    error TransferFailed();
    error ApproveFailed();
    error BidFailed();
    error InsufficientProfit(uint256 finalAmount, uint256 owed, uint256 minProfit);
}

/// Converts one planner step into its ABI form. Panics (assertion) on values the ABI cannot hold.
#[inline]
pub fn to_abi_step(s: &SwapStep) -> Step {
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

/// Inverse of [`to_abi_step`] (used by tests and replay tooling).
pub fn from_abi_step(s: &Step) -> SwapStep {
    use crate::types::VenueKind;
    let kind = match s.kind {
        0 => VenueKind::UniV2,
        1 => VenueKind::UniV3,
        2 => VenueKind::UniV4,
        3 => VenueKind::CurveStable,
        4 => VenueKind::CurveCrypto,
        5 => VenueKind::BalancerV2,
        6 => VenueKind::Erc4626,
        7 => VenueKind::LitePsm,
        8 => VenueKind::RingV2,
        k => panic!("unknown venue kind {k}"),
    };
    SwapStep {
        kind,
        pool: s.pool,
        pool_id: s.poolId,
        token_in: s.tokenIn,
        token_out: s.tokenOut,
        zero_for_one: s.zeroForOne,
        fee: s.fee.to::<u32>(),
        tick_spacing: s.tickSpacing.as_i32(),
        hooks: s.hooks,
        curve_i: s.curveI,
        curve_j: s.curveJ,
        flags: s.flags,
        amount_override: s.amountOverride,
    }
}

/// Encodes the `executeAndBid` calldata for a planned route.
///
/// Cold path (once per landed plan): the returned buffer is the only allocation besides the ABI
/// step array.
pub fn encode_execute_and_bid(route: &PlannedRoute) -> Bytes {
    assert!(route.step_count > 0 && route.step_count <= MAX_STEPS_PER_TX, "step_count out of range");
    assert!(route.bid_bps <= MAX_BID_BPS, "bid_bps above 100%");
    assert!(route.bid_bps == 0 || route.flash_token == addrs::WETH, "a bid needs WETH as the flash token");
    let mut steps: Vec<Step> = Vec::with_capacity(route.step_count);
    for i in 0..route.step_count {
        steps.push(to_abi_step(&route.steps[i]));
    }
    let call = executeAndBidCall {
        flashSource: route.flash_source as u8,
        token: route.flash_token,
        amountIn: route.amount_in,
        minProfit: route.min_profit,
        bidBps: U256::from(route.bid_bps),
        steps,
    };
    Bytes::from(call.abi_encode())
}

/// Decodes calldata produced by [`encode_execute_and_bid`] back into a route (planner fields that are
/// not part of the calldata keep their defaults).
pub fn decode_execute_and_bid(data: &[u8]) -> Result<PlannedRoute, alloy_sol_types::Error> {
    let call = executeAndBidCall::abi_decode(data)?;
    let mut route = PlannedRoute::default();
    assert!(call.steps.len() <= MAX_STEPS_PER_TX, "too many steps");
    route.step_count = call.steps.len();
    for (i, s) in call.steps.iter().enumerate() {
        route.steps[i] = from_abi_step(s);
    }
    route.flash_source = if call.flashSource == 0 { FlashSource::MorphoBlue } else { FlashSource::BalancerV2 };
    route.flash_token = call.token;
    route.amount_in = call.amountIn;
    route.min_profit = call.minProfit;
    route.bid_bps = call.bidBps.to::<u16>();
    Ok(route)
}

/// Uniswap V4 pool id: keccak256(abi.encode(PoolKey)). Native ETH is currency `Address::ZERO`.
pub fn v4_pool_id(currency0: Address, currency1: Address, fee: u32, tick_spacing: i32, hooks: Address) -> B256 {
    assert!(currency0 < currency1, "currencies must be sorted");
    let key = (currency0, currency1, U24::from(fee), I24::try_from(tick_spacing).expect("int24"), hooks);
    keccak256(key.abi_encode())
}

/// Builds the executor step that swaps along `edge` of the graph.
pub fn make_step(graph: &PoolGraph, edge: &Edge) -> SwapStep {
    let pool = graph.pool(edge.pool_id);
    let token_in = graph.tokens[edge.from_token.0 as usize].address;
    let token_out = graph.tokens[edge.to_token.0 as usize].address;
    let mut step = SwapStep {
        kind: pool.kind,
        pool: pool.address,
        token_in,
        token_out,
        zero_for_one: edge.zero_for_one,
        curve_i: edge.coin_i,
        curve_j: edge.coin_j,
        ..SwapStep::default()
    };
    match &pool.data {
        PoolData::UniV2(s) => step.fee = s.fee_ppm,
        PoolData::RingV2(s) => step.fee = s.v2.fee_ppm,
        // sellGem (zero_for_one) / buyGem: the executor reads tout and to18 from the PSM itself.
        PoolData::LitePsm(_) => {}
        PoolData::UniV3(s) => {
            step.fee = s.fee_ppm;
            step.tick_spacing = s.tick_spacing;
        }
        PoolData::UniV4(s) => {
            step.pool = addrs::UNI_V4_POOL_MANAGER;
            step.pool_id = s.pool_id;
            step.fee = s.fee_ppm;
            step.tick_spacing = s.tick_spacing;
            step.hooks = s.hooks;
            if s.currency0_is_eth {
                step.flags |= FLAG_NATIVE;
            }
        }
        PoolData::CurveStable(s) => step.flags = s.flags,
        PoolData::CurveCrypto(s) => step.flags = s.flags,
        PoolData::BalancerV2(s) => step.pool_id = s.pool_id,
        PoolData::Erc4626(_) => {}
    }
    step
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{BalancerV2State, CurveStableState, PoolEntry, TokenId, UniV2State, UniV4State, VenueKind};

    fn sample_route() -> PlannedRoute {
        let mut r = PlannedRoute::default();
        r.flash_source = FlashSource::BalancerV2;
        r.amount_in = U256::from(123_456_789_012_345_678u64);
        r.min_profit = U256::from(42u64);
        r.bid_bps = 8_500;
        r.step_count = 3;
        r.steps[0] = SwapStep {
            kind: VenueKind::UniV4,
            pool: addrs::UNI_V4_POOL_MANAGER,
            pool_id: B256::repeat_byte(0x44),
            token_in: addrs::WETH,
            token_out: addrs::USDC,
            zero_for_one: true,
            fee: 500,
            tick_spacing: -60,
            hooks: Address::repeat_byte(0x11),
            curve_i: 0,
            curve_j: 1,
            flags: FLAG_NATIVE,
            amount_override: U256::ZERO,
        };
        r.steps[1] = SwapStep { kind: VenueKind::CurveStable, curve_i: 2, curve_j: 0, flags: FLAG_UINT_INDEX | FLAG_UNDERLYING, amount_override: U256::from(7u64), ..SwapStep::default() };
        r.steps[2] = SwapStep { kind: VenueKind::Erc4626, zero_for_one: false, ..SwapStep::default() };
        r
    }

    #[test]
    fn calldata_roundtrip() {
        let route = sample_route();
        let data = encode_execute_and_bid(&route);
        assert_eq!(data[..4], executeAndBidCall::SELECTOR);
        let back = decode_execute_and_bid(&data).expect("decodes");
        assert_eq!(back.step_count, 3);
        assert_eq!(back.flash_source, FlashSource::BalancerV2);
        assert_eq!(back.flash_token, route.flash_token);
        assert_eq!(back.amount_in, route.amount_in);
        assert_eq!(back.min_profit, route.min_profit);
        assert_eq!(back.bid_bps, 8_500);
        for i in 0..3 {
            let (a, b) = (&route.steps[i], &back.steps[i]);
            assert_eq!((a.kind, a.pool, a.pool_id, a.token_in, a.token_out), (b.kind, b.pool, b.pool_id, b.token_in, b.token_out));
            assert_eq!((a.zero_for_one, a.fee, a.tick_spacing, a.hooks), (b.zero_for_one, b.fee, b.tick_spacing, b.hooks));
            assert_eq!((a.curve_i, a.curve_j, a.flags, a.amount_override), (b.curve_i, b.curve_j, b.flags, b.amount_override));
        }
    }

    #[test]
    fn selector_matches_the_solidity_signature() {
        // executeAndBid(uint8,address,uint256,uint256,uint256,(uint8,address,bytes32,address,address,bool,uint24,int24,address,uint8,uint8,uint8,uint256)[])
        let sig = "executeAndBid(uint8,address,uint256,uint256,uint256,(uint8,address,bytes32,address,address,bool,uint24,int24,address,uint8,uint8,uint8,uint256)[])";
        assert_eq!(executeAndBidCall::SIGNATURE, sig);
        assert_eq!(executeAndBidCall::SELECTOR[..], keccak256(sig)[..4]);
        assert_eq!(rescueCall::SIGNATURE, "rescue(address,address,uint256)");
    }

    #[test]
    fn abi_matches_the_solar_compiled_contract() {
        let json: serde_json::Value = serde_json::from_str(include_str!("../../../contracts/out/FlashArb.json")).expect("json");
        let abi = json["abi"].as_array().expect("abi array");
        let f = abi.iter().find(|e| e["name"] == "executeAndBid").expect("executeAndBid in abi");
        let inputs: Vec<(String, String)> = f["inputs"].as_array().unwrap().iter().map(|i| (i["name"].as_str().unwrap().to_string(), i["type"].as_str().unwrap().to_string())).collect();
        let names: Vec<&str> = inputs.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["flashSource", "token", "amountIn", "minProfit", "bidBps", "steps"]);
        let steps = f["inputs"][5]["components"].as_array().expect("step components");
        let comps: Vec<String> = steps.iter().map(|c| format!("{} {}", c["type"].as_str().unwrap(), c["name"].as_str().unwrap())).collect();
        assert_eq!(
            comps,
            [
                "uint8 kind", "address pool", "bytes32 poolId", "address tokenIn", "address tokenOut", "bool zeroForOne", "uint24 fee", "int24 tickSpacing", "address hooks",
                "uint8 curveI", "uint8 curveJ", "uint8 flags", "uint256 amountOverride"
            ]
        );
    }

    #[test]
    fn v4_pool_id_matches_known_keccak() {
        // abi.encode(PoolKey{ETH, USDC, 500, 10, 0}) hashed: the id is stable and sorted-currency checked.
        let id = v4_pool_id(Address::ZERO, addrs::USDC, 500, 10, Address::ZERO);
        let mut enc = [0u8; 160];
        enc[44..64].copy_from_slice(addrs::USDC.as_slice());
        enc[94..96].copy_from_slice(&500u16.to_be_bytes());
        enc[127] = 10;
        assert_eq!(id, keccak256(enc));
    }

    #[test]
    #[should_panic(expected = "bid needs WETH")]
    fn bid_requires_weth() {
        let mut r = sample_route();
        r.flash_token = addrs::USDC;
        let _ = encode_execute_and_bid(&r);
    }

    #[test]
    #[should_panic(expected = "bid_bps above 100%")]
    fn bid_cannot_exceed_100_percent() {
        let mut r = sample_route();
        r.bid_bps = 10_001;
        let _ = encode_execute_and_bid(&r);
    }

    #[test]
    #[should_panic(expected = "step_count out of range")]
    fn empty_route_is_rejected() {
        let mut r = sample_route();
        r.step_count = 0;
        let _ = encode_execute_and_bid(&r);
    }

    #[test]
    fn make_step_fills_every_venue_kind() {
        // PoolGraph::new_boxed builds ~10 MB on the stack before boxing: run on a big stack.
        std::thread::Builder::new().stack_size(256 << 20).spawn(make_step_body).unwrap().join().unwrap();
    }

    fn make_step_body() {
        let mut g = PoolGraph::new_boxed();
        let weth = g.register_token(addrs::WETH, 18);
        let usdc = g.register_token(addrs::USDC, 6);
        let v2 = g.add_pool(PoolEntry {
            id: Default::default(),
            kind: VenueKind::UniV2,
            address: Address::repeat_byte(0xa2),
            token0: usdc,
            token1: weth,
            token0_addr: addrs::USDC,
            token1_addr: addrs::WETH,
            active: true,
            data: PoolData::UniV2(UniV2State { reserve0: 1, reserve1: 1, fee_ppm: 3000 }),
        });
        let pool_id = v4_pool_id(Address::ZERO, addrs::USDC, 500, 10, Address::ZERO);
        let v4 = g.add_pool(PoolEntry {
            id: Default::default(),
            kind: VenueKind::UniV4,
            address: Address::ZERO,
            token0: weth,
            token1: usdc,
            token0_addr: addrs::WETH,
            token1_addr: addrs::USDC,
            active: true,
            data: PoolData::UniV4(UniV4State { pool_id, fee_ppm: 500, tick_spacing: 10, currency0_is_eth: true, ..Default::default() }),
        });
        let mut coins = [TokenId(0); crate::limits::MAX_CURVE_COINS];
        coins[0] = usdc;
        coins[1] = weth;
        let curve = g.add_pool(PoolEntry {
            id: Default::default(),
            kind: VenueKind::CurveStable,
            address: Address::repeat_byte(0xc3),
            token0: usdc,
            token1: weth,
            token0_addr: addrs::USDC,
            token1_addr: addrs::WETH,
            active: true,
            data: PoolData::CurveStable(CurveStableState { n_coins: 2, coins, flags: FLAG_NATIVE, ..Default::default() }),
        });
        let mut tokens = [TokenId(0); crate::limits::MAX_CURVE_COINS];
        tokens[0] = usdc;
        tokens[1] = weth;
        let bal = g.add_pool(PoolEntry {
            id: Default::default(),
            kind: VenueKind::BalancerV2,
            address: addrs::BALANCER_V2_VAULT,
            token0: usdc,
            token1: weth,
            token0_addr: addrs::USDC,
            token1_addr: addrs::WETH,
            active: true,
            data: PoolData::BalancerV2(BalancerV2State { pool_id: B256::repeat_byte(0xb1), n_tokens: 2, tokens, ..Default::default() }),
        });
        let find = |g: &PoolGraph, pid, from: TokenId| *g.outgoing_edges(from).iter().map(|&i| &g.edges[i as usize]).find(|e| e.pool_id == pid).expect("edge");

        let s = make_step(&g, &find(&g, v2, weth));
        assert_eq!((s.kind, s.pool, s.token_in, s.token_out, s.zero_for_one, s.fee), (VenueKind::UniV2, Address::repeat_byte(0xa2), addrs::WETH, addrs::USDC, false, 3000));
        let s = make_step(&g, &find(&g, v4, weth));
        assert_eq!((s.kind, s.pool, s.pool_id, s.flags, s.fee, s.tick_spacing, s.zero_for_one), (VenueKind::UniV4, addrs::UNI_V4_POOL_MANAGER, pool_id, FLAG_NATIVE, 500, 10, true));
        let s = make_step(&g, &find(&g, curve, usdc));
        assert_eq!((s.kind, s.curve_i, s.curve_j, s.flags), (VenueKind::CurveStable, 0, 1, FLAG_NATIVE));
        let s = make_step(&g, &find(&g, bal, weth));
        assert_eq!((s.kind, s.pool_id, s.token_in, s.token_out), (VenueKind::BalancerV2, B256::repeat_byte(0xb1), addrs::WETH, addrs::USDC));

        // LitePSM: token0 = gem (USDC), token1 = DAI; zero_for_one is sellGem.
        let dai = g.register_token(addrs::DAI, 18);
        let psm = g.add_pool(PoolEntry {
            id: Default::default(),
            kind: VenueKind::LitePsm,
            address: addrs::LITE_PSM_USDC_A,
            token0: usdc,
            token1: dai,
            token0_addr: addrs::USDC,
            token1_addr: addrs::DAI,
            active: true,
            data: PoolData::LitePsm(crate::types::LitePsmState { to18: 1_000_000_000_000, ..Default::default() }),
        });
        let s = make_step(&g, &find(&g, psm, usdc));
        assert_eq!((s.kind, s.pool, s.token_in, s.token_out, s.zero_for_one), (VenueKind::LitePsm, addrs::LITE_PSM_USDC_A, addrs::USDC, addrs::DAI, true));
        let s = make_step(&g, &find(&g, psm, dai));
        assert_eq!((s.kind, s.token_in, s.token_out, s.zero_for_one), (VenueKind::LitePsm, addrs::DAI, addrs::USDC, false));
        // Ring V2: the entry holds the underlying tokens, the executor wraps and unwraps itself.
        let wbtc = g.register_token(addrs::WBTC, 8);
        let ring = g.add_pool(PoolEntry {
            id: Default::default(),
            kind: VenueKind::RingV2,
            address: Address::repeat_byte(0xe7),
            token0: wbtc,
            token1: weth,
            token0_addr: addrs::WBTC,
            token1_addr: addrs::WETH,
            active: true,
            data: PoolData::RingV2(crate::types::RingV2State { v2: UniV2State { reserve0: 1, reserve1: 1, fee_ppm: 3000 }, ..Default::default() }),
        });
        let s = make_step(&g, &find(&g, ring, weth));
        assert_eq!((s.kind, s.pool, s.token_in, s.token_out, s.zero_for_one, s.fee), (VenueKind::RingV2, Address::repeat_byte(0xe7), addrs::WETH, addrs::WBTC, false, 3000));
    }
}
