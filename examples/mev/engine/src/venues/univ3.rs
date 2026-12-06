//! Exact Uniswap V3 / V4 concentrated-liquidity math (Q64.96 sqrt prices, multi-tick traversal).
//!
//! Zero heap allocations: every intermediate lives on the stack, the swap loop is bounded by the
//! number of initialized ticks in the pool ([ MAX_TICKS_PER_POOL ]) plus two, and the 512-bit
//! intermediates use fixed-size [ U512 ]. The code follows Uniswap's TickMath, SqrtPriceMath and
//! SwapMath (exact-input path) bit for bit.

use crate::limits::MAX_TICKS_PER_POOL;
use crate::types::TickEntry;
use alloy_primitives::{U256, aliases::U512, uint};

pub const MIN_TICK: i32 = -887_272;
pub const MAX_TICK: i32 = 887_272;
/// sqrt(1.0001^MIN_TICK) in Q96.
pub const MIN_SQRT_RATIO: U256 = uint!(4295128739_U256);
/// sqrt(1.0001^MAX_TICK) in Q96.
pub const MAX_SQRT_RATIO: U256 = uint!(1461446703485210103287273052203988822378723970342_U256);
pub const Q96: U256 = U256::from_limbs([0, 1u64 << 32, 0, 0]);
const FEE_DENOM: u64 = 1_000_000;

/// Narrows a 512-bit value that must fit in 256 bits.
#[inline]
pub(crate) fn narrow(x: U512) -> Option<U256> {
    if x.bit_len() > 256 {
        return None;
    }
    let l = x.as_limbs();
    Some(U256::from_limbs([l[0], l[1], l[2], l[3]]))
}

/// floor(a * b / c) with a 512-bit intermediate. Returns None on c == 0 or overflow past 256 bits.
#[inline]
pub(crate) fn mul_div(a: U256, b: U256, c: U256) -> Option<U256> {
    if c.is_zero() {
        return None;
    }
    let p = U512::from(a) * U512::from(b);
    narrow(p / U512::from(c))
}

/// ceil(a * b / c) with a 512-bit intermediate.
#[inline]
pub(crate) fn mul_div_up(a: U256, b: U256, c: U256) -> Option<U256> {
    if c.is_zero() {
        return None;
    }
    let p = U512::from(a) * U512::from(b);
    let c512 = U512::from(c);
    let (q, r) = (p / c512, p % c512);
    let q = if r.is_zero() { q } else { q + U512::from(1u8) };
    narrow(q)
}

#[inline]
fn div_up(a: U256, b: U256) -> U256 {
    assert!(!b.is_zero());
    let q = a / b;
    if (a % b).is_zero() { q } else { q + U256::from(1u8) }
}

/// Exact TickMath.getSqrtRatioAtTick.
pub fn get_sqrt_ratio_at_tick(tick: i32) -> U256 {
    assert!((MIN_TICK..=MAX_TICK).contains(&tick), "tick out of range");
    let abs = tick.unsigned_abs();
    let mut ratio = if abs & 0x1 != 0 { uint!(0xfffcb933bd6fad37aa2d162d1a594001_U256) } else { uint!(0x100000000000000000000000000000000_U256) };
    macro_rules! step {
        ($bit:expr, $c:expr) => {
            if abs & $bit != 0 {
                ratio = (ratio * $c) >> 128;
            }
        };
    }
    step!(0x2, uint!(0xfff97272373d413259a46990580e213a_U256));
    step!(0x4, uint!(0xfff2e50f5f656932ef12357cf3c7fdcc_U256));
    step!(0x8, uint!(0xffe5caca7e10e4e61c3624eaa0941cd0_U256));
    step!(0x10, uint!(0xffcb9843d60f6159c9db58835c926644_U256));
    step!(0x20, uint!(0xff973b41fa98c081472e6896dfb254c0_U256));
    step!(0x40, uint!(0xff2ea16466c96a3843ec78b326b52861_U256));
    step!(0x80, uint!(0xfe5dee046a99a2a811c461f1969c3053_U256));
    step!(0x100, uint!(0xfcbe86c7900a88aedcffc83b479aa3a4_U256));
    step!(0x200, uint!(0xf987a7253ac413176f2b074cf7815e54_U256));
    step!(0x400, uint!(0xf3392b0822b70005940c7a398e4b70f3_U256));
    step!(0x800, uint!(0xe7159475a2c29b7443b29c7fa6e889d9_U256));
    step!(0x1000, uint!(0xd097f3bdfd2022b8845ad8f792aa5825_U256));
    step!(0x2000, uint!(0xa9f746462d870fdf8a65dc1f90e061e5_U256));
    step!(0x4000, uint!(0x70d869a156d2a1b890bb3df62baf32f7_U256));
    step!(0x8000, uint!(0x31be135f97d08fd981231505542fcfa6_U256));
    step!(0x10000, uint!(0x9aa508b5b7a84e1c677de54f3e99bc9_U256));
    step!(0x20000, uint!(0x5d6af8dedb81196699c329225ee604_U256));
    step!(0x40000, uint!(0x2216e584f5fa1ea926041bedfe98_U256));
    step!(0x80000, uint!(0x48a170391f7dc42444e8fa2_U256));
    if tick > 0 {
        ratio = U256::MAX / ratio;
    }
    let low = ratio & uint!(0xffffffff_U256);
    (ratio >> 32) + if low.is_zero() { U256::ZERO } else { U256::from(1u8) }
}

/// Greatest tick whose sqrt ratio is <= sqrt_price (exact; binary search over [ get_sqrt_ratio_at_tick ],
/// at most 21 iterations).
pub fn get_tick_at_sqrt_ratio(sqrt_price: U256) -> i32 {
    assert!(sqrt_price >= MIN_SQRT_RATIO && sqrt_price < MAX_SQRT_RATIO, "sqrt price out of range");
    let (mut lo, mut hi) = (MIN_TICK, MAX_TICK);
    let mut iters = 0;
    while lo < hi {
        iters += 1;
        assert!(iters <= 24, "tick search bound");
        let mid = lo + (hi - lo + 1) / 2;
        if get_sqrt_ratio_at_tick(mid) <= sqrt_price {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

/// SqrtPriceMath.getAmount0Delta (token0 amount between two sqrt prices).
pub fn get_amount0_delta(mut sqrt_a: U256, mut sqrt_b: U256, liquidity: u128, round_up: bool) -> U256 {
    if sqrt_a > sqrt_b {
        core::mem::swap(&mut sqrt_a, &mut sqrt_b);
    }
    assert!(!sqrt_a.is_zero());
    let num1: U256 = U256::from(liquidity) << 96;
    let num2 = sqrt_b - sqrt_a;
    if round_up {
        let t = mul_div_up(num1, num2, sqrt_b).expect("amount0 delta overflow");
        div_up(t, sqrt_a)
    } else {
        mul_div(num1, num2, sqrt_b).expect("amount0 delta overflow") / sqrt_a
    }
}

/// SqrtPriceMath.getAmount1Delta.
pub fn get_amount1_delta(mut sqrt_a: U256, mut sqrt_b: U256, liquidity: u128, round_up: bool) -> U256 {
    if sqrt_a > sqrt_b {
        core::mem::swap(&mut sqrt_a, &mut sqrt_b);
    }
    let l = U256::from(liquidity);
    let d = sqrt_b - sqrt_a;
    if round_up { mul_div_up(l, d, Q96).expect("amount1 delta overflow") } else { mul_div(l, d, Q96).expect("amount1 delta overflow") }
}

fn next_sqrt_from_amount0_add(sqrt_p: U256, liquidity: u128, amount: U256) -> U256 {
    if amount.is_zero() {
        return sqrt_p;
    }
    let num1: U256 = U256::from(liquidity) << 96;
    let product = U512::from(amount) * U512::from(sqrt_p);
    if let Some(p256) = narrow(product) {
        let (den, ovf) = num1.overflowing_add(p256);
        if !ovf && den >= num1 {
            return mul_div_up(num1, sqrt_p, den).expect("next sqrt overflow");
        }
    }
    div_up(num1, num1 / sqrt_p + amount)
}

fn next_sqrt_from_amount1_add(sqrt_p: U256, liquidity: u128, amount: U256) -> U256 {
    assert!(liquidity != 0);
    let quotient = mul_div(amount, Q96, U256::from(liquidity)).expect("next sqrt overflow");
    sqrt_p + quotient
}

/// Result of one SwapMath.computeSwapStep (exact input).
#[derive(Clone, Copy, Debug)]
pub struct SwapStep {
    pub sqrt_next: U256,
    pub amount_in: U256,
    pub amount_out: U256,
    pub fee_amount: U256,
}

/// SwapMath.computeSwapStep for exact-input swaps. zero_for_one must equal (cur >= target) except
/// when cur == target, where the caller's direction wins (a zero-length step that crosses a tick).
pub fn compute_swap_step(cur: U256, target: U256, liquidity: u128, amount_remaining: U256, fee_ppm: u32, zero_for_one: bool) -> SwapStep {
    assert!((fee_ppm as u64) < FEE_DENOM, "fee too large");
    let fee = U256::from(fee_ppm);
    let denom = U256::from(FEE_DENOM);
    let remaining_less_fee = mul_div(amount_remaining, denom - fee, denom).expect("fee math");
    let mut amount_in = if zero_for_one { get_amount0_delta(target, cur, liquidity, true) } else { get_amount1_delta(cur, target, liquidity, true) };
    let sqrt_next = if remaining_less_fee >= amount_in {
        target
    } else if zero_for_one {
        next_sqrt_from_amount0_add(cur, liquidity, remaining_less_fee)
    } else {
        next_sqrt_from_amount1_add(cur, liquidity, remaining_less_fee)
    };
    let max = sqrt_next == target;
    let amount_out;
    if zero_for_one {
        if !max {
            amount_in = get_amount0_delta(sqrt_next, cur, liquidity, true);
        }
        amount_out = get_amount1_delta(sqrt_next, cur, liquidity, false);
    } else {
        if !max {
            amount_in = get_amount1_delta(cur, sqrt_next, liquidity, true);
        }
        amount_out = get_amount0_delta(cur, sqrt_next, liquidity, false);
    }
    let fee_amount = if !max { amount_remaining - amount_in } else { mul_div_up(amount_in, fee, denom - fee).expect("fee math") };
    SwapStep { sqrt_next, amount_in, amount_out, fee_amount }
}

/// Read-only view of a concentrated-liquidity pool for swap simulation.
#[derive(Clone, Copy, Debug)]
pub struct PoolView<'a> {
    pub sqrt_price_x96: U256,
    pub liquidity: u128,
    pub tick: i32,
    pub fee_ppm: u32,
    /// Initialized ticks, sorted ascending by tick.
    pub ticks: &'a [TickEntry],
}

/// Outcome of a simulated exact-input swap, including the pool's post-swap price state.
#[derive(Clone, Copy, Debug)]
pub struct SwapResult {
    pub amount_in_used: U256,
    pub amount_out: U256,
    pub sqrt_price_x96: U256,
    pub tick: i32,
    pub liquidity: u128,
}

#[inline]
fn try_add_liquidity(liquidity: u128, delta: i128) -> Option<u128> {
    if delta < 0 {
        liquidity.checked_sub(delta.unsigned_abs())
    } else {
        liquidity.checked_add(delta as u128)
    }
}

/// Simulates an exact-input swap across as many initialized ticks as needed (bounded by the tick
/// list length + 2 loop iterations). The swap runs until the input is consumed or the pool's price
/// limit (MIN/MAX sqrt ratio) is reached.
pub fn swap_exact_in(v: &PoolView<'_>, zero_for_one: bool, amount_in: U256) -> SwapResult {
    let ticks = v.ticks;
    let n = ticks.len();
    assert!(n <= MAX_TICKS_PER_POOL, "too many ticks");
    debug_assert!(ticks.windows(2).all(|w| w[0].tick < w[1].tick), "ticks must be sorted");
    let limit = if zero_for_one { MIN_SQRT_RATIO + U256::from(1u8) } else { MAX_SQRT_RATIO - U256::from(1u8) };
    let mut sqrt_price = v.sqrt_price_x96;
    let mut tick = v.tick;
    let mut liquidity = v.liquidity;
    let mut remaining = amount_in;
    let mut out_total = U256::ZERO;
    // Index of the first initialized tick strictly above the current tick.
    let first_gt = ticks.partition_point(|t| t.tick <= tick);
    let mut cursor: isize = if zero_for_one { first_gt as isize - 1 } else { first_gt as isize };
    let mut iters = 0usize;
    while !remaining.is_zero() && sqrt_price != limit {
        iters += 1;
        assert!(iters <= n + 3, "swap loop bound");
        let (tick_next, initialized) = if zero_for_one {
            if cursor >= 0 { (ticks[cursor as usize].tick, true) } else { (MIN_TICK, false) }
        } else if (cursor as usize) < n {
            (ticks[cursor as usize].tick, true)
        } else {
            (MAX_TICK, false)
        };
        let tick_next = tick_next.clamp(MIN_TICK, MAX_TICK);
        let sqrt_next = get_sqrt_ratio_at_tick(tick_next);
        let target = if zero_for_one { sqrt_next.max(limit) } else { sqrt_next.min(limit) };
        // A stale tick below the price on the wrong side would make the step run backwards.
        if (zero_for_one && target > sqrt_price) || (!zero_for_one && target < sqrt_price) {
            break;
        }
        let step = compute_swap_step(sqrt_price, target, liquidity, remaining, v.fee_ppm, zero_for_one);
        remaining -= step.amount_in + step.fee_amount;
        out_total += step.amount_out;
        let moved = step.sqrt_next != sqrt_price;
        sqrt_price = step.sqrt_next;
        if sqrt_price == sqrt_next {
            if initialized {
                let net = ticks[cursor as usize].liquidity_net;
                let signed = if zero_for_one {
                    match net.checked_neg() {
                        Some(d) => d,
                        None => {
                            liquidity = 0;
                            tick = tick_next - 1;
                            break;
                        }
                    }
                } else {
                    net
                };
                match try_add_liquidity(liquidity, signed) {
                    Some(next_liq) => liquidity = next_liq,
                    None => {
                        // A bounded local tick window can drift out of sync at the far boundary;
                        // stop conservatively instead of panicking on a live pool.
                        liquidity = 0;
                        tick = if zero_for_one { tick_next - 1 } else { tick_next };
                        break;
                    }
                }
                cursor += if zero_for_one { -1 } else { 1 };
            }
            tick = if zero_for_one { tick_next - 1 } else { tick_next };
        } else if moved {
            tick = get_tick_at_sqrt_ratio(sqrt_price);
        }
    }
    SwapResult { amount_in_used: amount_in - remaining, amount_out: out_total, sqrt_price_x96: sqrt_price, tick, liquidity }
}

/// sqrt price as f64 (Q96 -> real).
#[inline]
pub fn sqrt_price_f64(sqrt_price_x96: U256) -> f64 {
    f64::from(sqrt_price_x96) / 79_228_162_514_264_337_593_543_950_336.0
}

/// Marginal rate (token_out raw per token_in raw, after fee) at the current price.
pub fn spot_rate(sqrt_price_x96: U256, liquidity: u128, fee_ppm: u32, zero_for_one: bool) -> f64 {
    if liquidity == 0 || sqrt_price_x96.is_zero() {
        return 0.0;
    }
    let s = sqrt_price_f64(sqrt_price_x96);
    let price = s * s;
    let gamma = 1.0 - (fee_ppm as f64) / 1e6;
    if zero_for_one { price * gamma } else { gamma / price }
}

#[cfg(test)]
mod tests {
    use super::*;


    /// Uniswap V3 USDC/WETH 0.05 percent fee tier (0x88e6...5640) at block 26_570_000: slot0, liquidity and the 128 initialized
    /// ticks around the price, against QuoterV2 eth_call results (swaps that cross at most 4 ticks).
    #[test]
    fn v3_matches_mainnet_quoter_v2() {
        const TICKS: [(i32, i128); 128] = [
            (203100, -345186643985547),
            (203110, -1785783773287),
            (203120, -13112430859538378),
            (203130, -84814879777763),
            (203150, -4509438738346),
            (203160, -1229297613459751),
            (203170, -4983568443486),
            (203180, -53162681031344),
            (203190, -133021376562469950),
            (203200, -1171412315679643),
            (203210, -182718045138775),
            (203220, -998503418535906),
            (203230, -8085259635681),
            (203240, -45963872485168),
            (203250, -50629349716025),
            (203260, -913512624745918),
            (203270, -354433757869),
            (203280, -279886425634473),
            (203290, -8974441636449796),
            (203320, -329426606437716),
            (203330, -42823465704219),
            (203340, -23043675606220),
            (203360, 1219515622988546),
            (203370, -807442250921681),
            (203380, -1247207546336705),
            (203390, 157528086187454),
            (203400, -499511582802913),
            (203420, -7539956424959),
            (203430, -237069212854524),
            (203440, -26673185584649),
            (203450, 7177053266923356),
            (203460, -9871769690310),
            (203470, -14746179775776),
            (203480, 9083580500594856),
            (203490, -7243313706340),
            (203520, -48819770146524),
            (203530, -21813287953722895),
            (203540, -883815906941397),
            (203560, -42618509656642),
            (203580, -178977739403450),
            (203590, -2784873453872516),
            (203600, 739786025653181),
            (203630, -235480864914656),
            (203640, -598080051491778),
            (203660, 90091608352360285),
            (203670, -7513719529558113),
            (203680, 1704308950706098),
            (203690, 6638711601900271),
            (203700, 99833614841024868),
            (203710, 175763083355190929),
            (203720, -23848089411762),
            (203740, 60891494065014),
            (203770, 74346650953597563),
            (203780, 37593079364642),
            (203790, -37593079364642),
            (203810, -3477973185094492),
            (203820, -194464415372440),
            (203830, -1505744783901),
            (203840, -190075317894),
            (203860, -606980627530612),
            (203870, -4169770262840391),
            (203880, -1996369858844912),
            (203890, -299808795064126),
            (203900, -217940937517752),
            (203910, -199165009015859),
            (203940, 90039171260290735),
            (203950, -4168867109464529),
            (203960, -230849437782436),
            (203980, -263298476007050),
            (203990, 15213000014794),
            (204000, -58198974751739),
            (204020, 44625658605677),
            (204050, -1738655663839654),
            (204060, 10304251533457626),
            (204070, -412052526944787),
            (204080, 44749132440304),
            (204090, -1275001288020030),
            (204100, -99853883382282926),
            (204110, -176707182290070947),
            (204130, -21173915535375),
            (204150, -46368738309568),
            (204160, 527279115156),
            (204170, -78678718761782966),
            (204180, 1004655231506),
            (204190, -7656637467008),
            (204200, -9716518647225129),
            (204220, -493958532972354),
            (204230, -9811536182),
            (204240, -418727963568519),
            (204250, 222891639190284),
            (204260, 2298779606060458),
            (204270, -186512325341046),
            (204280, -56818936494621),
            (204290, -578732604492),
            (204300, -112408258373932),
            (204340, 1271477321368467),
            (204350, -1476644973975060),
            (204360, -219921232091797),
            (204380, -497297810940347),
            (204390, 86249643007776),
            (204420, -5091221814775),
            (204430, -90092145702891807),
            (204460, 50961239518004247),
            (204470, -87433885319463),
            (204490, -50952932466483857),
            (204500, -2626717350703997),
            (204520, -61439435019166),
            (204530, 21821905),
            (204540, -91587696614003602),
            (204560, -9521929554869430),
            (204570, 17618420282610),
            (204600, -102411895494),
            (204610, 779180288770516),
            (204620, -8836110738499403),
            (204630, 31772017782485),
            (204640, -1310140935173444),
            (204650, 84644554722165),
            (204660, -46120881468427),
            (204670, -483051636201822),
            (204680, -28970450893326),
            (204700, 17707397377352),
            (204710, -721318221347292),
            (204720, -44749132440304),
            (204740, -15366173844990572),
            (204750, 1086102387868252),
            (204770, 52373454387497867),
            (204790, -58556667865517),
            (204800, 8811768495241),
        ];
        // (zero_for_one, amount_in, quoter amount_out, ticks crossed)
        const QUOTES: [(bool, u128, u128, u32); 3] = [
            (true, 50000000000, 35740856444854052619, 4),
            (false, 10000000000000000000, 13948428464, 2),
            (true, 5000000, 3579526656521901, 1),
        ];
        let sqrt = uint!(2120391310948250253292112814318845_U256);
        let mut arr = [TickEntry::default(); MAX_TICKS_PER_POOL];
        for (k, (t, n)) in TICKS.iter().enumerate() {
            arr[k] = TickEntry { tick: *t, liquidity_net: *n };
        }
        let v = PoolView { sqrt_price_x96: sqrt, liquidity: 878219409818637777, tick: 203905, fee_ppm: 500, ticks: &arr[..TICKS.len()] };
        for (zfo, amt, out, crossed) in QUOTES {
            let r = swap_exact_in(&v, zfo, U256::from(amt));
            assert_eq!(r.amount_out, U256::from(out), "zfo={zfo} in={amt} (crossed {crossed})");
            assert_eq!(r.amount_in_used, U256::from(amt));
        }
    }

    #[test]
    fn tick_math_boundaries() {
        assert_eq!(get_sqrt_ratio_at_tick(MIN_TICK), MIN_SQRT_RATIO);
        assert_eq!(get_sqrt_ratio_at_tick(MAX_TICK), MAX_SQRT_RATIO);
        assert_eq!(get_sqrt_ratio_at_tick(0), Q96);
        // Known values from Uniswap's TickMath tests.
        assert_eq!(get_sqrt_ratio_at_tick(-1), uint!(79224201403219477170569942574_U256));
        assert_eq!(get_sqrt_ratio_at_tick(1), uint!(79232123823359799118286999568_U256));
        assert_eq!(get_sqrt_ratio_at_tick(50), uint!(79426470787362580746886972461_U256));
        assert_eq!(get_sqrt_ratio_at_tick(-50), uint!(79030349367926598376800521322_U256));
    }

    #[test]
    fn tick_roundtrip() {
        for t in [-887_272, -500_000, -201_234, -60, -1, 0, 1, 59, 60, 199_999, 887_271] {
            let s = get_sqrt_ratio_at_tick(t);
            assert_eq!(get_tick_at_sqrt_ratio(s), t, "tick {t}");
            if t < MAX_TICK - 1 {
                assert_eq!(get_tick_at_sqrt_ratio(get_sqrt_ratio_at_tick(t + 1) - U256::from(1u8)), t);
            }
        }
    }

    #[test]
    fn single_range_matches_closed_form() {
        // Liquidity 1e18 at price 1.0, no ticks: zero_for_one 1e15 in, 0.3% fee.
        let v = PoolView { sqrt_price_x96: Q96, liquidity: 1_000_000_000_000_000_000, tick: 0, fee_ppm: 3000, ticks: &[] };
        let r = swap_exact_in(&v, true, U256::from(1_000_000_000_000_000u64));
        // dx_eff = 0.997e15; out ~ L*dx_eff/(L+dx_eff) * ... = dx_eff / (1 + dx_eff/L) for price 1.
        let eff = 997_000_000_000_000f64;
        let expect = eff / (1.0 + eff / 1e18);
        let got = f64::from(r.amount_out);
        assert!((got - expect).abs() / expect < 1e-9, "got {got} expect {expect}");
        assert_eq!(r.amount_in_used, U256::from(1_000_000_000_000_000u64));
        assert!(r.sqrt_price_x96 < Q96);
        assert_eq!(r.liquidity, 1_000_000_000_000_000_000);
    }

    #[test]
    fn crosses_ticks_and_adjusts_liquidity() {
        // Position [-120, 120) with L = 1e18 plus a second [-60, 60) with +1e18 on top.
        let ticks = [
            TickEntry { tick: -120, liquidity_net: 1_000_000_000_000_000_000 },
            TickEntry { tick: -60, liquidity_net: 1_000_000_000_000_000_000 },
            TickEntry { tick: 60, liquidity_net: -1_000_000_000_000_000_000 },
            TickEntry { tick: 120, liquidity_net: -1_000_000_000_000_000_000 },
        ];
        let v = PoolView { sqrt_price_x96: Q96, liquidity: 2_000_000_000_000_000_000, tick: 0, fee_ppm: 500, ticks: &ticks };
        // Large enough to leave [-60,60) downward: price down by 0.6%+ needs ~6e15 token0... use 1e17.
        let r = swap_exact_in(&v, true, U256::from(8_000_000_000_000_000u64));
        assert!(r.tick < -60, "tick {}", r.tick);
        assert_eq!(r.liquidity, 1_000_000_000_000_000_000);
        // Going back up with the output must recover (almost) the input minus 2 fees and cross back up.
        let back = swap_exact_in(&PoolView { sqrt_price_x96: r.sqrt_price_x96, liquidity: r.liquidity, tick: r.tick, fee_ppm: 500, ticks: &ticks }, false, r.amount_out);
        let loss = f64::from(U256::from(8_000_000_000_000_000u64) - back.amount_out) / 8e15;
        assert!(loss > 0.0009 && loss < 0.0011, "round trip loss {loss}");
        // Monotone in the input across tick crossings.
        let mut last = U256::ZERO;
        for k in 1..25u64 {
            let o = swap_exact_in(&v, true, U256::from(k) * U256::from(300_000_000_000_000u64)).amount_out;
            assert!(o > last);
            last = o;
        }
    }

    #[test]
    fn exhausting_all_liquidity_stops_at_limit() {
        let ticks = [TickEntry { tick: -60, liquidity_net: 1_000_000_000_000_000 }, TickEntry { tick: 60, liquidity_net: -1_000_000_000_000_000 }];
        let v = PoolView { sqrt_price_x96: Q96, liquidity: 1_000_000_000_000_000, tick: 0, fee_ppm: 3000, ticks: &ticks };
        let huge = U256::from(10u8).pow(U256::from(30u8));
        let r = swap_exact_in(&v, false, huge);
        assert!(r.amount_in_used < huge);
        assert_eq!(r.liquidity, 0);
        // All token0 in the range was bought: bounded by the position's token0.
        let max0 = get_amount0_delta(Q96, get_sqrt_ratio_at_tick(60), 1_000_000_000_000_000, false);
        assert!(r.amount_out <= max0 + U256::from(1u8));
    }

    #[test]
    fn truncated_tick_window_underflow_stops_conservatively_without_panic() {
        // Simulate a stale/truncated tick window where crossing tick 60 subtracts more liquidity
        // than active liquidity, and crossing -60 downward also underflows.
        let ticks = [
            TickEntry { tick: -60, liquidity_net: 5_000_000_000_000_000 },
            TickEntry { tick: 60, liquidity_net: -5_000_000_000_000_000 },
        ];
        let v = PoolView {
            sqrt_price_x96: Q96,
            liquidity: 1_000_000_000_000_000,
            tick: 0,
            fee_ppm: 500,
            ticks: &ticks,
        };
        let huge = U256::from(10u8).pow(U256::from(24u8));
        let up = swap_exact_in(&v, false, huge);
        assert_eq!(up.liquidity, 0);
        assert_eq!(up.tick, 60);
        assert!(up.amount_out > U256::ZERO);
        assert!(up.amount_in_used < huge);

        let down = swap_exact_in(&v, true, huge);
        assert_eq!(down.liquidity, 0);
        assert_eq!(down.tick, -61);
        assert!(down.amount_out > U256::ZERO);
        assert!(down.amount_in_used < huge);
    }
}
