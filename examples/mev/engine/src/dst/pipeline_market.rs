//! Deterministic multi-venue market generator for the full-pipeline DST.
//!
//! One seed builds a graph with every venue kind the engine knows (V2, V3, V4, Curve stable and
//! crypto, Balancer weighted and stable, ERC-4626), mixed 6/8/18-decimal tokens priced from one
//! global price vector with per-pool mispricing (so cycles exist), and adversarial tick tables:
//! nearly full 128-entry tables, truncated windows, liquidity far below the nets the price must
//! cross, and i128::MIN / i128::MAX boundary nets.
//!
//! Adding a venue is one builder function plus one line in BUILDERS.
//! Generation runs once at start-up and allocates freely; the engine tick path never calls it.

use super::prng::Prng;
use crate::graph::PoolGraph;
use crate::limits::addrs;
use crate::limits::{MAX_CURVE_COINS, MAX_TICKS_PER_POOL};
use crate::strategy::fast_math::f64_to_u256;
use crate::types::*;
use crate::venues::univ3::{MAX_TICK, MIN_TICK, get_tick_at_sqrt_ratio};
use alloy_primitives::{Address, B256, U256};
use std::collections::BTreeMap;

pub const IDX_WETH: usize = 0;
pub const IDX_USDC: usize = 1;
pub const IDX_USDT: usize = 2;
pub const IDX_DAI: usize = 3;
pub const IDX_WBTC: usize = 4;
pub const IDX_CBBTC: usize = 5;
pub const IDX_SDAI: usize = 6;
pub const IDX_STETH: usize = 7;
pub const IDX_WSTETH: usize = 8;
pub const IDX_FRAX: usize = 9;
pub const IDX_LINK: usize = 10;
pub const IDX_UNI: usize = 11;
pub const IDX_CRVUSD: usize = 12;
pub const IDX_YVUSDC: usize = 13;

const USD: f64 = 1.0 / 3000.0;
/// Token table: (fixed address or synthetic, decimals, price in WETH per whole token).
const TOKEN_TABLE: [(Option<Address>, u8, f64); 14] = [
    (Some(addrs::WETH), 18, 1.0),
    (Some(addrs::USDC), 6, USD),
    (Some(addrs::USDT), 6, USD),
    (Some(addrs::DAI), 18, USD),
    (Some(addrs::WBTC), 8, 30.0),
    (None, 8, 30.0),
    (None, 18, 1.11 * USD),
    (None, 18, 0.9995),
    (None, 18, 1.18),
    (None, 18, USD),
    (None, 18, 0.005),
    (None, 18, 0.0027),
    (None, 18, USD),
    (None, 9, 1.04 * USD),
];

#[derive(Clone, Copy, Debug)]
pub struct TokenInfo {
    pub id: TokenId,
    pub addr: Address,
    pub decimals: u8,
    /// WETH per whole token.
    pub price: f64,
}

impl TokenInfo {
    /// Value in wei of one raw unit.
    pub fn unit_wei(&self) -> f64 {
        self.price * 1e18 / 10f64.powi(self.decimals as i32)
    }
}

/// How a concentrated-liquidity pool is shaped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConcStyle {
    Normal,
    /// 64 nested positions with 128 distinct initialized ticks: the table is exactly full.
    Dense,
    /// Only a narrow window of the real tick table is known.
    Truncated,
    /// Active liquidity far below the negative nets the price must cross, plus i128::MIN/MAX nets.
    Underflow,
}

pub struct MarketBuilder {
    pub graph: Box<PoolGraph>,
    pub tokens: Vec<TokenInfo>,
    serial: u64,
}

/// A builder takes the market, the generator stream and the 0-based index of the pool within its venue.
pub type BuilderFn = fn(&mut MarketBuilder, &mut Prng, usize);

/// (venue name, pools per scale unit, builder). New venue: one function + one line here.
pub const BUILDERS: [(&str, usize, BuilderFn); 10] = [
    ("univ2", 30, build_v2),
    ("univ3", 24, build_v3),
    ("univ4", 12, build_v4),
    ("curve_stable", 4, build_curve_stable),
    ("curve_crypto", 3, build_curve_crypto),
    ("balancer_weighted", 5, build_balancer_weighted),
    ("balancer_stable", 2, build_balancer_stable),
    ("erc4626", 3, build_erc4626),
    ("lite_psm", 1, build_lite_psm),
    ("ring_v2", 4, build_ring_v2),
];

fn noise(rng: &mut Prng, bps: u64) -> f64 {
    1.0 + (rng.next_below(2 * bps + 1) as f64 - bps as f64) / 10_000.0
}

fn log_uniform(rng: &mut Prng, lo: f64, hi: f64) -> f64 {
    assert!(lo > 0.0 && hi > lo);
    lo * (hi / lo).powf(rng.next_below(1_000_001) as f64 / 1e6)
}

fn f64_u128(x: f64) -> u128 {
    if !(x > 1.0) {
        1
    } else if x >= 3.0e38 {
        300_000_000_000_000_000_000_000_000_000_000_000_000u128
    } else {
        x as u128
    }
}

fn u(x: u128) -> U256 {
    U256::from(x)
}

impl MarketBuilder {
    pub fn new() -> Self {
        Self { graph: PoolGraph::new_boxed(), tokens: Vec::new(), serial: 0 }
    }

    fn register_table(&mut self) {
        assert!(self.tokens.is_empty());
        for (i, (addr, dec, price)) in TOKEN_TABLE.iter().enumerate() {
            let a = addr.unwrap_or_else(|| {
                let mut b = [0u8; 20];
                b[0] = 0x10 + i as u8;
                b[19] = i as u8;
                Address::from(b)
            });
            let id = self.graph.register_token(a, *dec);
            self.tokens.push(TokenInfo { id, addr: a, decimals: *dec, price: *price });
        }
    }

    fn next_serial(&mut self) -> u64 {
        self.serial += 1;
        self.serial
    }

    fn pool_address(&mut self) -> Address {
        let s = self.next_serial();
        let mut b = [0u8; 20];
        b[0] = 0xd0;
        b[12..20].copy_from_slice(&s.to_be_bytes());
        Address::from(b)
    }

    fn pool_id32(&mut self, tag: u8) -> B256 {
        let s = self.next_serial();
        let mut b = [0u8; 32];
        b[0] = tag;
        b[24..32].copy_from_slice(&s.to_be_bytes());
        B256::from(b)
    }

    /// Two distinct tokens, WETH on one side with 65 % probability.
    fn pair(&self, rng: &mut Prng) -> (usize, usize) {
        let n = self.tokens.len();
        let a = if rng.chance(6500) { IDX_WETH } else { rng.pick_index(n) };
        let mut b = rng.pick_index(n);
        let mut guard = 0;
        while b == a {
            b = rng.pick_index(n);
            guard += 1;
            assert!(guard < 256);
        }
        (a, b)
    }

    fn distinct(&self, rng: &mut Prng, from: &[usize], n: usize) -> [usize; MAX_CURVE_COINS] {
        assert!(n >= 2 && n <= MAX_CURVE_COINS && from.len() >= n);
        let mut out = [usize::MAX; MAX_CURVE_COINS];
        let mut k = 0;
        let mut guard = 0;
        while k < n {
            let c = from[rng.pick_index(from.len())];
            if !out[..k].contains(&c) {
                out[k] = c;
                k += 1;
            }
            guard += 1;
            assert!(guard < 4096);
        }
        out
    }

    fn add(&mut self, entry: PoolEntry) -> PoolId {
        self.graph.add_pool(entry)
    }
}

impl Default for MarketBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Order a token pair by address like a real V2/V3 pool.
fn ordered(a: &TokenInfo, b: &TokenInfo) -> (TokenInfo, TokenInfo) {
    if a.addr < b.addr { (*a, *b) } else { (*b, *a) }
}

fn build_v2(mb: &mut MarketBuilder, rng: &mut Prng, _i: usize) {
    let (a, b) = mb.pair(rng);
    let (ta, tb) = (mb.tokens[a], mb.tokens[b]);
    let v = log_uniform(rng, 3.0, 3000.0) * 1e18;
    let mis = if rng.chance(600) { 500 } else { 60 };
    let ra = v / ta.unit_wei() * noise(rng, mis);
    let rb = v / tb.unit_wei() * noise(rng, mis);
    let (t0, t1) = ordered(&ta, &tb);
    let (r0, r1) = if t0.addr == ta.addr { (ra, rb) } else { (rb, ra) };
    let fee_ppm = [3000u32, 3000, 3000, 2500, 1000, 500][rng.pick_index(6)];
    let address = mb.pool_address();
    mb.add(PoolEntry {
        id: PoolId(0),
        kind: VenueKind::UniV2,
        address,
        token0: t0.id,
        token1: t1.id,
        token0_addr: t0.addr,
        token1_addr: t1.addr,
        active: true,
        data: PoolData::UniV2(UniV2State { reserve0: f64_u128(r0), reserve1: f64_u128(r1), fee_ppm }),
    });
}

struct Conc {
    sqrt_price_x96: U256,
    liquidity: u128,
    tick: i32,
    tick_count: u16,
    ticks: [TickEntry; MAX_TICKS_PER_POOL],
}

fn conc_state(rng: &mut Prng, t0: &TokenInfo, t1: &TokenInfo, spacing: i32, style: ConcStyle) -> Conc {
    let mis = if rng.chance(600) { 500 } else { 50 };
    let p = t0.unit_wei() / t1.unit_wei() * noise(rng, mis);
    let sqrt_p = p.sqrt();
    let lo_sqrt = u(4_295_128_740);
    let hi_sqrt = U256::from_limbs([0x0000_0000_0000_0000, 0, 0, 0]) + crate::venues::univ3::MAX_SQRT_RATIO - U256::from(2u8);
    let sqrt_price_x96 = f64_to_u256(sqrt_p * 79_228_162_514_264_337_593_543_950_336.0).max(lo_sqrt).min(hi_sqrt);
    let tick = get_tick_at_sqrt_ratio(sqrt_price_x96);
    let base = tick.div_euclid(spacing) * spacing;
    // Depth of one side in wei -> liquidity L whose token1 side is worth that.
    let depth = log_uniform(rng, 4.0, 1500.0) * 1e18;
    let l_f = depth / (sqrt_p * t1.unit_wei());
    let l_unit = l_f.clamp(1.0e3, 1.0e30);

    // Positions as (lower, upper, liquidity).
    let mut positions: Vec<(i32, i32, u128)> = Vec::new();
    match style {
        ConcStyle::Dense => {
            // 128 strictly increasing ticks centred on the price, nested pairing: every position straddles it.
            let mut ts = [0i32; 128];
            let mut off = -64i64 * spacing as i64;
            for t in ts.iter_mut() {
                off += spacing as i64 * (1 + rng.next_below(3) as i64);
                *t = (base as i64 + off).clamp(MIN_TICK as i64 + 1, MAX_TICK as i64 - 1) as i32;
            }
            let shift = base as i64 - ts[63] as i64;
            for t in ts.iter_mut() {
                *t = (*t as i64 + shift).clamp(MIN_TICK as i64 + 1, MAX_TICK as i64 - 1) as i32;
            }
            for k in 1..128 {
                if ts[k] <= ts[k - 1] {
                    ts[k] = ts[k - 1] + 1;
                }
            }
            for k in 0..64 {
                let l = f64_u128(l_unit * (0.1 + rng.next_below(1000) as f64 / 1000.0));
                positions.push((ts[k], ts[127 - k], l));
            }
        }
        _ => {
            let m = 3 + rng.next_below(36) as i32;
            let mut lo = -(1 + rng.next_below(6) as i32) * spacing;
            let mut hi = (1 + rng.next_below(6) as i32) * spacing;
            for _ in 0..m {
                let l = f64_u128(l_unit * (0.1 + rng.next_below(1500) as f64 / 1000.0));
                positions.push((base + lo, base + hi + spacing, l));
                lo -= (1 + rng.next_below(4) as i32) * spacing;
                hi += (1 + rng.next_below(4) as i32) * spacing;
            }
            // Out-of-the-money single-sided positions.
            for _ in 0..rng.next_below(10) {
                let up = rng.chance(5000);
                let d0 = (3 + rng.next_below(60) as i32) * spacing;
                let w = (1 + rng.next_below(30) as i32) * spacing;
                let l = f64_u128(l_unit * (0.05 + rng.next_below(500) as f64 / 1000.0));
                if up {
                    positions.push((base + d0, base + d0 + w, l));
                } else {
                    positions.push((base - d0 - w, base - d0, l));
                }
            }
        }
    }
    let mut net: BTreeMap<i32, i128> = BTreeMap::new();
    let mut liquidity: u128 = 0;
    for &(lo, hi, l) in &positions {
        let (lo, hi) = (lo.clamp(MIN_TICK, MAX_TICK), hi.clamp(MIN_TICK, MAX_TICK));
        if lo >= hi {
            continue;
        }
        *net.entry(lo).or_insert(0) += l as i128;
        *net.entry(hi).or_insert(0) -= l as i128;
        if lo <= tick && tick < hi {
            liquidity = liquidity.saturating_add(l);
        }
    }
    let mut all: Vec<TickEntry> = net.into_iter().map(|(tick, liquidity_net)| TickEntry { tick, liquidity_net }).collect();
    if style == ConcStyle::Truncated || style == ConcStyle::Underflow {
        let w = (2 + rng.next_below(5) as i32) * spacing;
        let kept: Vec<TickEntry> = all.iter().copied().filter(|t| (t.tick - tick).abs() <= w).collect();
        if kept.len() >= 2 {
            all = kept;
        }
    }
    if all.len() > MAX_TICKS_PER_POOL {
        let split = all.partition_point(|t| t.tick <= tick);
        let lo_i = split.saturating_sub(MAX_TICKS_PER_POOL / 2);
        let hi_i = (lo_i + MAX_TICKS_PER_POOL).min(all.len());
        let lo_i = hi_i.saturating_sub(MAX_TICKS_PER_POOL);
        all = all[lo_i..hi_i].to_vec();
    }
    if style == ConcStyle::Underflow {
        liquidity = (liquidity / 4096).max(1);
        if all.len() + 2 <= MAX_TICKS_PER_POOL {
            let lowest = all.first().map(|t| t.tick).unwrap_or(base);
            let highest = all.last().map(|t| t.tick).unwrap_or(base);
            let lo_t = (lowest - spacing * 50).max(MIN_TICK + 1);
            let hi_t = (highest + spacing * 50).min(MAX_TICK - 1);
            all.insert(0, TickEntry { tick: lo_t, liquidity_net: i128::MIN });
            all.push(TickEntry { tick: hi_t, liquidity_net: i128::MAX });
        }
    }
    all.sort_by_key(|t| t.tick);
    all.dedup_by_key(|t| t.tick);
    assert!(all.len() <= MAX_TICKS_PER_POOL);
    let mut ticks = [TickEntry::default(); MAX_TICKS_PER_POOL];
    ticks[..all.len()].copy_from_slice(&all);
    Conc { sqrt_price_x96, liquidity: liquidity.max(1), tick, tick_count: all.len() as u16, ticks }
}

const CONC_STYLES: [ConcStyle; 8] = [
    ConcStyle::Normal,
    ConcStyle::Dense,
    ConcStyle::Normal,
    ConcStyle::Truncated,
    ConcStyle::Normal,
    ConcStyle::Underflow,
    ConcStyle::Dense,
    ConcStyle::Normal,
];

fn build_v3(mb: &mut MarketBuilder, rng: &mut Prng, i: usize) {
    let (a, b) = mb.pair(rng);
    let (t0, t1) = ordered(&mb.tokens[a], &mb.tokens[b]);
    let (fee_ppm, spacing) = [(100u32, 1i32), (500, 10), (3000, 60), (3000, 60), (10_000, 200)][rng.pick_index(5)];
    let style = CONC_STYLES[i % CONC_STYLES.len()];
    let c = conc_state(rng, &t0, &t1, spacing, style);
    let address = mb.pool_address();
    mb.add(PoolEntry {
        id: PoolId(0),
        kind: VenueKind::UniV3,
        address,
        token0: t0.id,
        token1: t1.id,
        token0_addr: t0.addr,
        token1_addr: t1.addr,
        active: true,
        data: PoolData::UniV3(UniV3State {
            sqrt_price_x96: c.sqrt_price_x96,
            liquidity: c.liquidity,
            tick: c.tick,
            fee_ppm,
            tick_spacing: spacing,
            tick_count: c.tick_count,
            ticks: c.ticks,
        }),
    });
}

fn build_v4(mb: &mut MarketBuilder, rng: &mut Prng, i: usize) {
    // Every second pool is a native-ETH pool (currency0 = ETH, modelled as the WETH token).
    let eth_pool = i % 2 == 0;
    let (t0, t1) = if eth_pool {
        let mut b = rng.pick_index(mb.tokens.len());
        while b == IDX_WETH {
            b = rng.pick_index(mb.tokens.len());
        }
        (mb.tokens[IDX_WETH], mb.tokens[b])
    } else {
        let (a, b) = mb.pair(rng);
        ordered(&mb.tokens[a], &mb.tokens[b])
    };
    let (fee_ppm, spacing) = [(100u32, 1i32), (500, 10), (3000, 60), (10_000, 200)][rng.pick_index(4)];
    let style = CONC_STYLES[(i / 2 + i) % CONC_STYLES.len()];
    let c = conc_state(rng, &t0, &t1, spacing, style);
    let pool_id = mb.pool_id32(0x44);
    // Dynamic-fee pools start with a non-zero lp fee; others use the immutable key fee.
    let swap_fee_ppm = if rng.chance(4000) { 100 + rng.next_below(9000) as u32 } else { 0 };
    mb.add(PoolEntry {
        id: PoolId(0),
        kind: VenueKind::UniV4,
        address: addrs::UNI_V4_POOL_MANAGER,
        token0: t0.id,
        token1: t1.id,
        token0_addr: t0.addr,
        token1_addr: t1.addr,
        active: true,
        data: PoolData::UniV4(UniV4State {
            pool_id,
            hooks: Address::ZERO,
            sqrt_price_x96: c.sqrt_price_x96,
            liquidity: c.liquidity,
            tick: c.tick,
            fee_ppm,
            swap_fee_ppm,
            tick_spacing: spacing,
            currency0_is_eth: eth_pool,
            tick_count: c.tick_count,
            ticks: c.ticks,
        }),
    });
}

const STABLES: [usize; 5] = [IDX_USDC, IDX_USDT, IDX_DAI, IDX_FRAX, IDX_CRVUSD];

fn build_curve_stable(mb: &mut MarketBuilder, rng: &mut Prng, i: usize) {
    let n = 2 + i % 2;
    let coins = mb.distinct(rng, &STABLES, n);
    let total = log_uniform(rng, 20.0, 3000.0) * 1e18;
    let (amp, amp_precision, fee_1e10) = [(2000u64, 1u64, 4_000_000u64), (400, 1, 1_000_000), (200_000, 100, 3_000_000)][rng.pick_index(3)];
    let mut st = CurveStableState { n_coins: n as u8, amp: u(amp as u128), amp_precision, fee_1e10, flags: 0, ..Default::default() };
    let heavy = rng.chance(500);
    for k in 0..n {
        let t = mb.tokens[coins[k]];
        let skew = if heavy { noise(rng, 6000) } else { noise(rng, 2500) };
        st.coins[k] = t.id;
        st.coin_addrs[k] = t.addr;
        st.balances[k] = u(f64_u128(total / n as f64 / t.unit_wei() * skew));
        st.rates[k] = U256::from(10u64).pow(U256::from(36 - t.decimals as u64));
    }
    let address = mb.pool_address();
    let (c0, c1) = (mb.tokens[coins[0]], mb.tokens[coins[1]]);
    mb.add(PoolEntry {
        id: PoolId(0),
        kind: VenueKind::CurveStable,
        address,
        token0: c0.id,
        token1: c1.id,
        token0_addr: c0.addr,
        token1_addr: c1.addr,
        active: true,
        data: PoolData::CurveStable(st),
    });
}

const CRYPTO_SET: [usize; 8] = [IDX_WETH, IDX_WBTC, IDX_CBBTC, IDX_USDC, IDX_USDT, IDX_LINK, IDX_UNI, IDX_WSTETH];

fn build_curve_crypto(mb: &mut MarketBuilder, rng: &mut Prng, i: usize) {
    let n = 2 + i % 2;
    let mut coins = mb.distinct(rng, &CRYPTO_SET, n);
    if i == 0 {
        // Tricrypto-like: USDT / WBTC / WETH, numeraire first.
        coins = [IDX_USDT, IDX_WBTC, IDX_WETH, usize::MAX];
    }
    let n = if i == 0 { 3 } else { n };
    let (amp, gamma, fee) = if n == 3 { (821_254u128, 33_227_107_850_500u128, 27_598_640u64) } else { (400_000, 145_000_000_000_000, 3_000_000) };
    let v = log_uniform(rng, 20.0, 2000.0);
    let p0 = mb.tokens[coins[0]].price;
    let mut st = CurveCryptoState { n_coins: n as u8, amp: u(amp), gamma: u(gamma), fee_1e10: fee, flags: 1 << 1, ..Default::default() };
    let mut xp = [0f64; MAX_CURVE_COINS];
    for k in 0..n {
        let t = mb.tokens[coins[k]];
        let ps = 1e18 * t.price / p0 * if k == 0 { 1.0 } else { noise(rng, 100) };
        st.coins[k] = t.id;
        st.coin_addrs[k] = t.addr;
        st.precisions[k] = U256::from(10u64).pow(U256::from(18 - t.decimals as u64));
        st.price_scales[k] = u(f64_u128(ps));
        let whole = v / t.price * noise(rng, 100);
        st.balances[k] = u(f64_u128(whole * 10f64.powi(t.decimals as i32)));
        xp[k] = f64::from(st.balances[k]) * f64::from(st.precisions[k]) * ps / 1e18;
    }
    let geo = (0..n).map(|k| xp[k].max(1.0).ln()).sum::<f64>() / n as f64;
    st.d = u(f64_u128(n as f64 * geo.exp()));
    let address = mb.pool_address();
    let (c0, c1) = (mb.tokens[coins[0]], mb.tokens[coins[1]]);
    mb.add(PoolEntry {
        id: PoolId(0),
        kind: VenueKind::CurveCrypto,
        address,
        token0: c0.id,
        token1: c1.id,
        token0_addr: c0.addr,
        token1_addr: c1.addr,
        active: true,
        data: PoolData::CurveCrypto(st),
    });
}

const WEIGHTED_SETS: [&[u64]; 5] = [&[800, 200], &[500, 500], &[600, 400], &[334, 333, 333], &[400, 300, 300]];
const BAL_TOKENS: [usize; 8] = [IDX_WETH, IDX_WBTC, IDX_LINK, IDX_UNI, IDX_USDC, IDX_DAI, IDX_WSTETH, IDX_CBBTC];

fn build_balancer_weighted(mb: &mut MarketBuilder, rng: &mut Prng, i: usize) {
    let w = WEIGHTED_SETS[i % WEIGHTED_SETS.len()];
    let n = w.len();
    let coins = mb.distinct(rng, &BAL_TOKENS, n);
    let total = log_uniform(rng, 30.0, 4000.0) * 1e18;
    let pool_id = mb.pool_id32(0xb2);
    let fee = [1_000_000_000_000_000u64, 3_000_000_000_000_000, 10_000_000_000_000_000][rng.pick_index(3)];
    let mut st = BalancerV2State { pool_id, n_tokens: n as u8, swap_fee: u(fee as u128), is_stable: false, ..Default::default() };
    for k in 0..n {
        let t = mb.tokens[coins[k]];
        st.tokens[k] = t.id;
        st.token_addrs[k] = t.addr;
        st.weights[k] = u(w[k] as u128 * 1_000_000_000_000_000);
        st.balances[k] = u(f64_u128(total * (w[k] as f64 / 1000.0) / t.unit_wei() * noise(rng, 80)));
    }
    let (c0, c1) = (mb.tokens[coins[0]], mb.tokens[coins[1]]);
    mb.add(PoolEntry {
        id: PoolId(0),
        kind: VenueKind::BalancerV2,
        address: addrs::BALANCER_V2_VAULT,
        token0: c0.id,
        token1: c1.id,
        token0_addr: c0.addr,
        token1_addr: c1.addr,
        active: true,
        data: PoolData::BalancerV2(st),
    });
}

fn build_balancer_stable(mb: &mut MarketBuilder, rng: &mut Prng, i: usize) {
    let n = 2 + i % 2;
    let coins = mb.distinct(rng, &STABLES, n);
    let total = log_uniform(rng, 20.0, 2000.0) * 1e18;
    let pool_id = mb.pool_id32(0xb3);
    let mut st = BalancerV2State { pool_id, n_tokens: n as u8, swap_fee: u(100_000_000_000_000), is_stable: true, amp: u(1_000_000), ..Default::default() };
    for k in 0..n {
        let t = mb.tokens[coins[k]];
        st.tokens[k] = t.id;
        st.token_addrs[k] = t.addr;
        st.scaling_factors[k] = U256::from(10u64).pow(U256::from(18 - t.decimals as u64));
        st.balances[k] = u(f64_u128(total / n as f64 / t.unit_wei() * noise(rng, 1500)));
    }
    let (c0, c1) = (mb.tokens[coins[0]], mb.tokens[coins[1]]);
    mb.add(PoolEntry {
        id: PoolId(0),
        kind: VenueKind::BalancerV2,
        address: addrs::BALANCER_V2_VAULT,
        token0: c0.id,
        token1: c1.id,
        token0_addr: c0.addr,
        token1_addr: c1.addr,
        active: true,
        data: PoolData::BalancerV2(st),
    });
}

fn build_erc4626(mb: &mut MarketBuilder, rng: &mut Prng, i: usize) {
    // (asset, share, assets per share, decimals offset)
    let (asset, share, ratio, offset) = match i {
        0 => (IDX_DAI, IDX_SDAI, 1.11, 0u8),
        1 => (IDX_STETH, IDX_WSTETH, 1.18 / 0.9995, 0),
        2 => (IDX_USDC, IDX_YVUSDC, 1.04, 3),
        _ => (IDX_USDT, IDX_YVUSDC, 1.0, 3),
    };
    let (ta, ts) = (mb.tokens[asset], mb.tokens[share]);
    let tvl = log_uniform(rng, 30.0, 3000.0);
    let shares_whole = tvl / ts.price;
    let r = ratio * noise(rng, 30);
    let mut virtual_offset = offset;
    if i >= 3 || rng.chance(1500) {
        virtual_offset |= if rng.chance(5000) { Erc4626State::FLAG_NO_REDEEM } else { Erc4626State::FLAG_NO_DEPOSIT };
    }
    let st = Erc4626State {
        asset: ta.id,
        share: ts.id,
        asset_addr: ta.addr,
        share_addr: ts.addr,
        total_assets: u(f64_u128(shares_whole * r * 10f64.powi(ta.decimals as i32))),
        total_supply: u(f64_u128(shares_whole * 10f64.powi(ts.decimals as i32))),
        virtual_offset,
        ..Default::default()
    };
    let address = mb.pool_address();
    mb.add(PoolEntry {
        id: PoolId(0),
        kind: VenueKind::Erc4626,
        address,
        token0: ta.id,
        token1: ts.id,
        token0_addr: ta.addr,
        token1_addr: ts.addr,
        active: true,
        data: PoolData::Erc4626(st),
    });
}

fn build_lite_psm(mb: &mut MarketBuilder, rng: &mut Prng, i: usize) {
    // Cap to 1 PSM per market (matching mainnet USDC-A; MAX_LITE_PSMS = 4).
    if i >= 1 {
        return;
    }
    let (tu, td) = (mb.tokens[IDX_USDC], mb.tokens[IDX_DAI]);
    let gem_whole = log_uniform(rng, 200_000.0, 5_000_000.0);
    let dai_whole = log_uniform(rng, 200_000.0, 5_000_000.0);
    let tin = if rng.chance(2_000) { rng.next_below(5) * 1_000_000_000_000_000 } else { 0 } as u128;
    let tout = if rng.chance(2_000) { rng.next_below(5) * 1_000_000_000_000_000 } else { 0 } as u128;
    let address = mb.pool_address();
    let pocket = mb.pool_address();
    let st = LitePsmState {
        tin,
        tout,
        gem_balance: f64_u128(gem_whole * 1e6),
        dai_balance: f64_u128(dai_whole * 1e18),
        to18: 1_000_000_000_000,
        pocket,
    };
    mb.add(PoolEntry {
        id: PoolId(0),
        kind: VenueKind::LitePsm,
        address,
        token0: tu.id,
        token1: td.id,
        token0_addr: tu.addr,
        token1_addr: td.addr,
        active: true,
        data: PoolData::LitePsm(st),
    });
}

fn build_ring_v2(mb: &mut MarketBuilder, rng: &mut Prng, i: usize) {
    let pairs = [
        (IDX_WETH, IDX_WBTC),
        (IDX_WETH, IDX_USDC),
        (IDX_WETH, IDX_USDT),
        (IDX_WBTC, IDX_USDC),
    ];
    let (a, b) = pairs[i % pairs.len()];
    let (t0, t1) = (mb.tokens[a], mb.tokens[b]);
    let tvl = log_uniform(rng, 10.0, 400.0);
    let skew = noise(rng, 90);
    let r0 = f64_u128((tvl * 0.5 / t0.price) * 10f64.powi(t0.decimals as i32));
    let r1 = f64_u128((tvl * 0.5 * skew / t1.price) * 10f64.powi(t1.decimals as i32));
    // Exercise both fully-backed and partially/unbacked Ring fwTokens (exact boundary tested!).
    let (backing0, backing1) = match i % 4 {
        0 | 1 => (r0.saturating_mul(2), r1.saturating_mul(2)),
        2 => (r0 / 3, r1 / 3),
        _ => (r0 / 200, r1.saturating_mul(2)),
    };
    let address = mb.pool_address();
    let fw0 = mb.pool_address();
    let fw1 = mb.pool_address();
    let st = RingV2State {
        v2: UniV2State { reserve0: r0, reserve1: r1, fee_ppm: 3000 },
        backing0,
        backing1,
        fw0,
        fw1,
    };
    mb.add(PoolEntry {
        id: PoolId(0),
        kind: VenueKind::RingV2,
        address,
        token0: t0.id,
        token1: t1.id,
        token0_addr: t0.addr,
        token1_addr: t1.addr,
        active: true,
        data: PoolData::RingV2(st),
    });
}

/// Build a market of scale units (1 = about 85 pools across all 9 venues). Deterministic in rng.
pub fn build_market(rng: &mut Prng, scale: usize) -> MarketBuilder {
    assert!((1..=6).contains(&scale));
    let mut mb = MarketBuilder::new();
    mb.register_table();
    for (_, base, f) in BUILDERS.iter() {
        for i in 0..base * scale {
            f(&mut mb, rng, i);
        }
    }
    mb
}
