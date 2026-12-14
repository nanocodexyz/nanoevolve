//! Sky / MakerDAO Clipper Dutch auction scanner, Abacus price-decay math, and encoder.
//!
//! MakerDAO / Sky Liquidation 2.0 sells seized vault collateral via Clipper Dutch auctions:
//! - `IClipper.list()` enumerates active auction IDs.
//! - `IClipper.sales(id)` returns `(pos, tab[RAD=1e45], lot[WAD=1e18], usr, tic, top[RAY=1e27])`.
//! - An `Abacus` calculator decays the price from `top` down over `elapsed = now - tic`.
//! - Once `price_ray < dex_spot_price_ray`, `FlashLiquidator.executeSkyClipperLiquidation`
//!   flashloans DAI, calls `Clipper.take(id, amt, maxPrice, ...)` (or joins/exits via DaiJoin & GemJoin),
//!   sells collateral on DEX, repays the flashloan, and bids to `block.coinbase`.

use super::abi::{FlashKind, executeSkyClipperLiquidationCall, to_liq_abi_step};
use super::oracle::{TOKEN_DAI, TOKEN_WBTC, TOKEN_WETH, TOKEN_WSTETH};
use crate::types::SwapStep;
use alloy_primitives::{Address, B256, Bytes, U256, address, b256};
use alloy_sol_types::SolCall;

// Canonical Sky / MakerDAO Liquidation 2.0 contracts on Ethereum mainnet.
pub const SKY_VAT: Address = address!("35D1b3F3D7966A1DFe207aa4514C12a259A0492B");
pub const SKY_DAI_JOIN: Address = address!("9759A6Ac90977b93B58547b4A71c78317f391A28");
pub const SKY_DOG: Address = address!("135954d155898D42C90D2a57824C690e0c7BEf1B");

pub const SKY_GEM_JOIN_ETH_A: Address = address!("2F0b23f53734252Bda2277357e97e1517d6B042A");
pub const SKY_GEM_JOIN_WSTETH_A: Address = address!("10CD5fbe1b404B7E19Ef964B63939907bdaf42E2");
pub const SKY_GEM_JOIN_WSTETH_B: Address = address!("248cCBf4864221fC0E840F29BB042ad5bFC89B5c");
pub const SKY_GEM_JOIN_WBTC_A: Address = address!("BF72Da2Bd84c5170618Fbe5914B0ECA9638d5eb5");
pub const SKY_GEM_JOIN_WBTC_B: Address = address!("fA8c996e158B80D77FbD0082BB437556A65B96E0");
pub const SKY_GEM_JOIN_WBTC_C: Address = address!("7f62f9592b823331E012D3c5DdF2A7714CfB9de2");

pub const SKY_CLIP_ETH_A: Address = address!("c67963a226eddd77B91aD8c421630A1b0AdFF270");
pub const SKY_CLIP_ETH_B: Address = address!("2268436954624cE669205D214451F94e6A19E67B");
pub const SKY_CLIP_ETH_C: Address = address!("F0646529a19a2520e35b324fE90E1b215206A868");
pub const SKY_CLIP_WSTETH_A: Address = address!("3ea60191b7d5990a3544B6Ef89985150C4098761");
pub const SKY_CLIP_WSTETH_B: Address = address!("95279d0728f84F8c9607311441bD205121221700");
pub const SKY_CLIP_WBTC_A: Address = address!("55754328eA241A1b091315826a30bD3131A658D9");
pub const SKY_CLIP_WBTC_B: Address = address!("B39a00825A27b0f479916640E8E81D9aC28111b2");
pub const SKY_CLIP_WBTC_C: Address = address!("90a99D3962a421E535F7f09a43069f9A5C22320A");

/// IClipper.list() -> uint256[] selector (0x0474f06f).
pub const SEL_CLIPPER_LIST: [u8; 4] = [0x04, 0x74, 0xf0, 0x6f];
/// IClipper.sales(uint256) -> (uint256 pos, uint256 tab, uint256 lot, address usr, uint96 tic, uint256 top) selector (0xe000431d).
pub const SEL_CLIPPER_SALES: [u8; 4] = [0xe0, 0x00, 0x43, 0x1d];
/// IClipper.getStatus(uint256) -> (bool needsRedo, uint256 price, uint256 lot, uint256 tab) selector (0x852580e9).
pub const SEL_CLIPPER_GET_STATUS: [u8; 4] = [0x85, 0x25, 0x80, 0xe9];

/// Kick(uint256 indexed id, uint256 top, uint256 tab, uint256 lot, address indexed usr, address indexed kpr, uint256 coin) topic0.
pub const TOPIC_KICK: B256 = b256!("13d76d0990184323b66f904b8e6091937690f74d35e54c5d72f5f24d47c2463a");
/// Take(uint256 indexed id, uint256 max, uint256 price, uint256 owe, uint256 tab, uint256 lot, address indexed usr) topic0.
pub const TOPIC_TAKE: B256 = b256!("787424b83847f63a84979760072909692b305411622a40687d7d0066a1674d61");

pub const WAD: u128 = 1_000_000_000_000_000_000;
/// MakerDAO RAY = 10^27.
pub const RAY: u128 = 1_000_000_000_000_000_000_000_000_000;
/// Fractional buy sizes in bps for large Clipper lots.
pub const CLIPPER_FRACTION_BPS: [u16; 5] = [10_000, 5_000, 2_500, 1_000, 500];

/// MakerDAO Abacus Dutch auction price decay function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbacusKind {
    /// `price(dur) = top * (tau - dur) / tau` for `dur < tau`, else `0`.
    LinearDecrease { tau: u64 },
    /// `price(dur) = top * (cut_ray / RAY)^(dur / step)`.
    StairstepExponential { step: u64, cut_ray: u128 },
    /// `price(dur) = top * (cut_ray / RAY)^dur`.
    Exponential { cut_ray: u128 },
}

impl Default for AbacusKind {
    fn default() -> Self {
        // Canonical Sky Clipper default: 1% drop every 90 seconds (cut = 0.99e27, step = 90s).
        Self::StairstepExponential { step: 90, cut_ray: 990_000_000_000_000_000_000_000_000 }
    }
}

/// Configuration for one Sky / MakerDAO Clipper ilk.
#[derive(Clone, Copy, Debug, Default)]
pub struct ClipperMarket {
    pub clipper: Address,
    pub gem_join: Address,
    pub dai_join: Address,
    pub col_token: Address,
    pub col_decimals: u8,
    pub debt_token: Address,
    pub abacus: AbacusKind,
    /// Max auction duration before `redo` is required (typically 8400s = 140m).
    pub tail_secs: u64,
    /// Minimum price fraction of `top` in RAY before `redo` is required (typically 0.4e27).
    pub cusp_ray: u128,
    /// Dust limit `chost` in RAD (1e45); remaining `tab` after partial take must be 0 or >= `chost`.
    pub chost_rad: U256,
    pub active: bool,
}

/// One active Clipper Dutch auction entry from `IClipper.sales(auction_id)`.
#[derive(Clone, Copy, Debug, Default)]
pub struct ClipperSale {
    pub market_idx: u16,
    pub auction_id: u64,
    /// Total DAI to raise in RAD (1e45).
    pub tab_rad: U256,
    /// Collateral lot available in WAD (1e18).
    pub lot_wad: U256,
    pub usr: Address,
    /// Auction start timestamp (seconds).
    pub tic: u64,
    /// Starting price in RAY (1e27).
    pub top_ray: U256,
    pub active: bool,
}

/// Evaluated Sky Clipper auction purchase plan.
#[derive(Clone, Copy, Debug)]
pub struct ClipperLiqPlan {
    pub clipper: Address,
    pub auction_id: U256,
    /// Collateral amount to buy in WAD (1e18), matching `Clipper.take(..., amt, ...)`.
    pub amt: U256,
    /// Maximum acceptable price in RAY (1e27).
    pub max_price: U256,
    pub gem_join: Address,
    pub dai_join: Address,
    pub col_token: Address,
    pub debt_token: Address,
    /// DAI debt required in WAD (1e18), rounded up.
    pub debt_amt: U256,
    /// Expected collateral in native `col_token` decimals.
    pub expected_col_out: U256,
    pub current_price_ray: U256,
    pub discount_vs_spot_bps: u16,
}

/// Exact integer RAY exponentiation `(x / RAY)^n * RAY`.
#[inline]
pub fn rpow(mut x: U256, mut n: u64) -> U256 {
    let ray = U256::from(RAY);
    let half = ray / U256::from(2u64);
    let mut z = if (n & 1) != 0 { x } else { ray };
    n >>= 1;
    while n > 0 {
        x = (x.saturating_mul(x).saturating_add(half)) / ray;
        if (n & 1) != 0 {
            z = (z.saturating_mul(x).saturating_add(half)) / ray;
        }
        n >>= 1;
    }
    z
}

/// Computes current Clipper Dutch auction price in RAY (1e27) after `elapsed_secs`.
pub fn compute_auction_price_ray(abacus: AbacusKind, top_ray: U256, elapsed_secs: u64) -> U256 {
    if top_ray.is_zero() {
        return U256::ZERO;
    }
    let ray = U256::from(RAY);
    match abacus {
        AbacusKind::LinearDecrease { tau } => {
            if tau == 0 || elapsed_secs >= tau {
                U256::ZERO
            } else {
                top_ray.saturating_mul(U256::from(tau - elapsed_secs)) / U256::from(tau)
            }
        }
        AbacusKind::StairstepExponential { step, cut_ray } => {
            if step == 0 || cut_ray == 0 || cut_ray > RAY {
                return U256::ZERO;
            }
            let steps = elapsed_secs / step;
            let mult = rpow(U256::from(cut_ray), steps);
            top_ray.saturating_mul(mult) / ray
        }
        AbacusKind::Exponential { cut_ray } => {
            if cut_ray == 0 || cut_ray > RAY {
                return U256::ZERO;
            }
            let mult = rpow(U256::from(cut_ray), elapsed_secs);
            top_ray.saturating_mul(mult) / ray
        }
    }
}

/// Returns the earliest elapsed duration (in seconds) when the auction price drops strictly below
/// `spot_ray`, or `None` if it never crosses within 24 hours.
pub fn time_to_cross_spot_secs(abacus: AbacusKind, top_ray: U256, spot_ray: U256) -> Option<u64> {
    if spot_ray.is_zero() || top_ray.is_zero() {
        return None;
    }
    if top_ray < spot_ray {
        return Some(0);
    }
    match abacus {
        AbacusKind::LinearDecrease { tau } => {
            if tau == 0 {
                return None;
            }
            // top * (tau - t) / tau < spot  =>  t > tau * (top - spot) / top
            let num = U256::from(tau).saturating_mul(top_ray - spot_ray);
            let t = (num / top_ray).saturating_to::<u64>().saturating_add(1);
            (t <= tau).then_some(t)
        }
        AbacusKind::StairstepExponential { .. } | AbacusKind::Exponential { .. } => {
            let mut lo = 0u64;
            let mut hi = 86_400u64;
            if compute_auction_price_ray(abacus, top_ray, hi) >= spot_ray {
                return None;
            }
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if compute_auction_price_ray(abacus, top_ray, mid) < spot_ray {
                    hi = mid;
                } else {
                    lo = mid + 1;
                }
            }
            Some(lo)
        }
    }
}

/// Decodes ABI-encoded `IClipper.list() -> uint256[]` response into auction IDs.
pub fn decode_clipper_list(raw: &[u8]) -> Vec<u64> {
    if raw.len() < 64 {
        return Vec::new();
    }
    let off = U256::from_be_slice(&raw[..32]).saturating_to::<usize>();
    if off.saturating_add(32) > raw.len() {
        return Vec::new();
    }
    let len = U256::from_be_slice(&raw[off..off + 32]).saturating_to::<usize>().min(256);
    let mut ids = Vec::with_capacity(len);
    for i in 0..len {
        let pos = off + 32 + i * 32;
        if pos + 32 > raw.len() {
            break;
        }
        let id = U256::from_be_slice(&raw[pos..pos + 32]).saturating_to::<u64>();
        if id > 0 {
            ids.push(id);
        }
    }
    ids
}

/// Decodes ABI-encoded `IClipper.sales(uint256)` response into a `ClipperSale`.
pub fn decode_clipper_sale(market_idx: u16, auction_id: u64, raw: &[u8]) -> Option<ClipperSale> {
    // 6 words: pos, tab, lot, usr, tic, top
    if raw.len() < 192 {
        return None;
    }
    let tab_rad = U256::from_be_slice(&raw[32..64]);
    let lot_wad = U256::from_be_slice(&raw[64..96]);
    let usr = Address::from_slice(&raw[108..128]);
    let tic = U256::from_be_slice(&raw[128..160]).saturating_to::<u64>();
    let top_ray = U256::from_be_slice(&raw[160..192]);
    let active = !tab_rad.is_zero() && !lot_wad.is_zero() && tic > 0 && !top_ray.is_zero();
    Some(ClipperSale { market_idx, auction_id, tab_rad, lot_wad, usr, tic, top_ray, active })
}

/// Evaluates a Clipper auction at 100% size against `dex_spot_ray` (DAI per 1 WAD collateral * 1e27).
pub fn evaluate_sale(market: &ClipperMarket, sale: &ClipperSale, now_ts: u64, dex_spot_ray: U256) -> Option<ClipperLiqPlan> {
    evaluate_sale_scaled(market, sale, now_ts, dex_spot_ray, 10_000)
}

/// Evaluates a fractional tranche (`frac_bps` in `1..=10_000`) of a Clipper Dutch auction.
pub fn evaluate_sale_scaled(
    market: &ClipperMarket,
    sale: &ClipperSale,
    now_ts: u64,
    dex_spot_ray: U256,
    frac_bps: u16,
) -> Option<ClipperLiqPlan> {
    if !market.active || !sale.active || frac_bps == 0 || frac_bps > 10_000 || dex_spot_ray.is_zero() {
        return None;
    }
    if sale.lot_wad.is_zero() || sale.tab_rad.is_zero() || sale.top_ray.is_zero() || now_ts < sale.tic {
        return None;
    }
    let elapsed = now_ts - sale.tic;
    if market.tail_secs > 0 && elapsed > market.tail_secs {
        // Needs Clipper.redo() before taking.
        return None;
    }

    let ray = U256::from(RAY);
    let price_ray = compute_auction_price_ray(market.abacus, sale.top_ray, elapsed);
    if price_ray.is_zero() {
        return None;
    }
    // Check cusp: price < top * cusp / RAY requires redo().
    if market.cusp_ray > 0 {
        let min_cusp_price = sale.top_ray.saturating_mul(U256::from(market.cusp_ray)) / ray;
        if price_ray < min_cusp_price {
            return None;
        }
    }

    // Must cross below DEX spot price to be profitable!
    if price_ray >= dex_spot_ray {
        return None;
    }

    let discount_vs_spot_bps = ((dex_spot_ray - price_ray).saturating_mul(U256::from(10_000u64)) / dex_spot_ray)
        .saturating_to::<u16>();
    if discount_vs_spot_bps == 0 {
        return None;
    }

    // Max collateral purchasable without exceeding tab: min(lot, tab_rad / price_ray)
    let max_amt_for_tab = sale.tab_rad / price_ray;
    let max_amt = sale.lot_wad.min(max_amt_for_tab);
    if max_amt.is_zero() {
        return None;
    }

    let mut amt = max_amt.saturating_mul(U256::from(frac_bps)) / U256::from(10_000u64);
    if amt.is_zero() {
        return None;
    }

    // Enforce Maker chost dust invariant: if partial take leaves 0 < rem_tab < chost, reject partial.
    let owe_rad = amt.saturating_mul(price_ray);
    let rem_tab = sale.tab_rad.saturating_sub(owe_rad);
    if amt < sale.lot_wad && !rem_tab.is_zero() && rem_tab < market.chost_rad {
        if frac_bps == 10_000 {
            amt = max_amt;
        } else {
            return None;
        }
    }

    let final_owe_rad = amt.saturating_mul(price_ray);
    // DAI needed in WAD (1e18), rounding up: ceil(owe_rad / RAY)
    let debt_amt = final_owe_rad.saturating_add(ray - U256::from(1u64)) / ray;
    if debt_amt.is_zero() {
        return None;
    }

    // Convert amt (WAD=1e18) to native collateral decimals (e.g. 8 for WBTC).
    let expected_col_out = if market.col_decimals < 18 {
        let mut scale = U256::from(1u64);
        for _ in 0..(18 - market.col_decimals) {
            scale = scale.saturating_mul(U256::from(10u64));
        }
        amt / scale
    } else {
        amt
    };
    if expected_col_out.is_zero() {
        return None;
    }

    Some(ClipperLiqPlan {
        clipper: market.clipper,
        auction_id: U256::from(sale.auction_id),
        amt,
        max_price: price_ray,
        gem_join: market.gem_join,
        dai_join: market.dai_join,
        col_token: market.col_token,
        debt_token: market.debt_token,
        debt_amt,
        expected_col_out,
        current_price_ray: price_ray,
        discount_vs_spot_bps,
    })
}

/// Encodes `FlashLiquidator.executeSkyClipperLiquidation(...)` calldata matching the shared ABI contract.
#[allow(clippy::too_many_arguments)]
pub fn encode_execute_sky_clipper_liquidation(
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
    swap_steps: &[SwapStep],
    profit_steps: &[SwapStep],
    min_profit: U256,
    coinbase_bid: U256,
) -> Bytes {
    assert!(clipper != Address::ZERO, "clipper must be non-zero");
    assert!(!amt.is_zero() && !debt_amt.is_zero(), "amt and debt_amt must be > 0");
    assert!(!swap_steps.is_empty(), "Sky Clipper liquidation requires swap steps");
    let call = executeSkyClipperLiquidationCall {
        clipper,
        auctionId: auction_id,
        amt,
        maxPrice: max_price,
        gemJoin: gem_join,
        daiJoin: dai_join,
        colToken: col_token,
        debtToken: debt_token,
        debtAmt: debt_amt,
        flashKind: flash_kind as u8,
        swapSteps: swap_steps.iter().map(to_liq_abi_step).collect(),
        profitSteps: profit_steps.iter().map(to_liq_abi_step).collect(),
        minProfit: min_profit,
        coinbaseBid: coinbase_bid,
    };
    Bytes::from(call.abi_encode())
}

fn seed_clipper(clipper: Address, gem_join: Address, col_token: Address, col_decimals: u8) -> ClipperMarket {
    ClipperMarket {
        clipper,
        gem_join,
        dai_join: SKY_DAI_JOIN,
        col_token,
        col_decimals,
        debt_token: TOKEN_DAI,
        abacus: AbacusKind::StairstepExponential {
            step: 90,
            cut_ray: 990_000_000_000_000_000_000_000_000, // -1% every 90s
        },
        tail_secs: 8_400,
        cusp_ray: 400_000_000_000_000_000_000_000_000, // 0.40 RAY
        chost_rad: U256::from(10_000u64) * U256::from(WAD) * U256::from(RAY), // 10,000 DAI dust
        active: true,
    }
}

/// Canonical Ethereum mainnet Sky / MakerDAO Clipper markets.
pub fn mainnet_seed_clippers() -> Vec<ClipperMarket> {
    vec![
        seed_clipper(SKY_CLIP_ETH_A, SKY_GEM_JOIN_ETH_A, TOKEN_WETH, 18),
        seed_clipper(SKY_CLIP_ETH_B, SKY_GEM_JOIN_ETH_A, TOKEN_WETH, 18),
        seed_clipper(SKY_CLIP_ETH_C, SKY_GEM_JOIN_ETH_A, TOKEN_WETH, 18),
        seed_clipper(SKY_CLIP_WSTETH_A, SKY_GEM_JOIN_WSTETH_A, TOKEN_WSTETH, 18),
        seed_clipper(SKY_CLIP_WSTETH_B, SKY_GEM_JOIN_WSTETH_B, TOKEN_WSTETH, 18),
        seed_clipper(SKY_CLIP_WBTC_A, SKY_GEM_JOIN_WBTC_A, TOKEN_WBTC, 8),
        seed_clipper(SKY_CLIP_WBTC_B, SKY_GEM_JOIN_WBTC_B, TOKEN_WBTC, 8),
        seed_clipper(SKY_CLIP_WBTC_C, SKY_GEM_JOIN_WBTC_C, TOKEN_WBTC, 8),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::VenueKind;

    #[test]
    fn abacus_decay_curves_and_spot_crossing_math_are_exact() {
        let top = U256::from(3_900u64) * U256::from(RAY); // $3,900 starting price (1.3x of $3,000)
        let spot = U256::from(3_000u64) * U256::from(RAY);

        // 1. Linear decrease over tau=3900s: drops $1/s -> crosses $3,000 at 901s
        let lin = AbacusKind::LinearDecrease { tau: 3_900 };
        assert_eq!(compute_auction_price_ray(lin, top, 900), spot);
        assert_eq!(time_to_cross_spot_secs(lin, top, spot), Some(901));

        // 2. StairstepExponential (-1% per 90s): 0.99^27 = 0.7623 < 3000/3900 (0.7692) -> 27 * 90 = 2430s
        let stair = AbacusKind::StairstepExponential { step: 90, cut_ray: 990_000_000_000_000_000_000_000_000 };
        let t_cross = time_to_cross_spot_secs(stair, top, spot).expect("must cross");
        assert_eq!(t_cross, 27 * 90);
        assert!(compute_auction_price_ray(stair, top, t_cross) < spot);
        assert!(compute_auction_price_ray(stair, top, t_cross - 1) >= spot);
    }

    #[test]
    fn clipper_sale_evaluates_profitable_cross_and_enforces_tail_and_chost() {
        let mkt = mainnet_seed_clippers()[0]; // ETH-A
        let top_ray = U256::from(3_300u64) * U256::from(RAY);
        let spot_ray = U256::from(3_000u64) * U256::from(RAY);
        let sale = ClipperSale {
            market_idx: 0,
            auction_id: 42,
            tab_rad: U256::from(50_000u64) * U256::from(WAD) * U256::from(RAY), // 50,000 DAI
            lot_wad: U256::from(20 * WAD), // 20 WETH
            usr: address!("6666666666666666666666666666666666666666"),
            tic: 1_700_000_000,
            top_ray,
            active: true,
        };

        // At t+90s (price = 3267 > 3000 spot) -> not yet profitable
        assert!(evaluate_sale(&mkt, &sale, 1_700_000_090, spot_ray).is_none());

        // At t+1350s (15 steps: 3300 * 0.99^15 ≈ 2838 < 3000 spot -> ~5.4% discount!)
        let plan = evaluate_sale(&mkt, &sale, 1_700_001_350, spot_ray).expect("must be profitable");
        assert_eq!(plan.auction_id, U256::from(42u64));
        assert!(plan.discount_vs_spot_bps >= 500 && plan.discount_vs_spot_bps <= 600);
        assert!(plan.debt_amt <= U256::from(50_000 * WAD) + U256::from(1u64));

        // Expired past tail_secs (8400s) -> rejected (needs redo)
        assert!(evaluate_sale(&mkt, &sale, 1_700_009_000, spot_ray).is_none());
    }

    #[test]
    fn encode_execute_sky_clipper_liquidation_roundtrips() {
        let step = SwapStep {
            kind: VenueKind::UniV3,
            pool: address!("C2e9F25Be6257c210d7Adf0D4Cd6E3E881ba25f8"),
            token_in: TOKEN_WETH,
            token_out: TOKEN_DAI,
            fee: 3000,
            tick_spacing: 60,
            ..SwapStep::default()
        };
        let cd = encode_execute_sky_clipper_liquidation(
            SKY_CLIP_ETH_A,
            U256::from(42u64),
            U256::from(15 * WAD),
            U256::from(2_850u64) * U256::from(RAY),
            SKY_GEM_JOIN_ETH_A,
            SKY_DAI_JOIN,
            TOKEN_WETH,
            TOKEN_DAI,
            U256::from(42_750 * WAD),
            FlashKind::BalancerV3,
            &[step],
            &[],
            U256::from(50_000_000_000_000_000u128),
            U256::from(9_000u64),
        );
        assert_eq!(&cd[..4], &executeSkyClipperLiquidationCall::SELECTOR);
        let dec = executeSkyClipperLiquidationCall::abi_decode(&cd).expect("decodes cleanly");
        assert_eq!(dec.clipper, SKY_CLIP_ETH_A);
        assert_eq!(dec.auctionId, U256::from(42u64));
        assert_eq!(dec.flashKind, FlashKind::BalancerV3 as u8);
    }
}
