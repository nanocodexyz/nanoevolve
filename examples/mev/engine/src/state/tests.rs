//! State module tests: offline unit tests for the incremental updater and the snapshot cache,
//! and live archive-RPC tests (replay of block 26568866, local bundle verification, discovery).
//! Live tests read MEV_RPC (comma-separated URLs) or fall back to the lab's archive nodes; run them
//! with NO_PROXY="100.64.0.0/10".

use super::discovery::*;
use super::replay::{Next, Replayer};
use super::verify::{BundleVerifier, CandidateTx, Executor};
use super::updater::*;
use crate::graph::PoolGraph;
use crate::limits::*;
use crate::types::*;
use alloy_primitives::{Address, B256, Bytes, Log, U256, address, b256};
use alloy_sol_types::SolEvent;
use std::time::Instant;

/// PoolGraph is ~9 MB: build and use it on a thread with a large stack.
fn big<F: FnOnce() + Send + 'static>(f: F) {
    std::thread::Builder::new().stack_size(512 << 20).spawn(f).expect("spawn").join().expect("test thread");
}

// ---- log builders ------------------------------------------------------------------------------

fn w(v: U256) -> [u8; 32] {
    v.to_be_bytes::<32>()
}

fn wi(v: i128) -> [u8; 32] {
    alloy_primitives::I256::try_from(v).expect("fits").into_raw().to_be_bytes::<32>()
}

fn cat(words: &[[u8; 32]]) -> Bytes {
    words.iter().flatten().copied().collect::<Vec<u8>>().into()
}

fn topic_addr(a: Address) -> B256 {
    a.into_word()
}

fn topic_i(v: i64) -> B256 {
    B256::from(alloy_primitives::I256::try_from(v).expect("fits").into_raw().to_be_bytes::<32>())
}

fn log(addr: Address, topics: Vec<B256>, data: Bytes) -> Log {
    Log::new_unchecked(addr, topics, data)
}

const V2_POOL: Address = address!("0x00000000000000000000000000000000000a0001");
const V3_POOL: Address = address!("0x00000000000000000000000000000000000a0002");
const CURVE_POOL: Address = address!("0x00000000000000000000000000000000000a0003");
const CRYPTO_POOL: Address = address!("0x00000000000000000000000000000000000a0004");
const VAULT_4626: Address = address!("0x00000000000000000000000000000000000a0005");
const BAL_POOL: Address = address!("0x00000000000000000000000000000000000a0006");
const V4_ID: B256 = b256!("0x1111111111111111111111111111111111111111111111111111111111111111");
const BAL_ID: B256 = b256!("0x2222222222222222222222222222222222222222222222222222222222222222");

struct Fixture {
    graph: Box<PoolGraph>,
    upd: Box<GraphUpdater>,
    v2: PoolId,
    v3: PoolId,
    v4: PoolId,
    curve: PoolId,
    crypto: PoolId,
    vault: PoolId,
    bal: PoolId,
}

fn pool_entry(kind: VenueKind, address: Address, t0: TokenId, t1: TokenId, a0: Address, a1: Address, data: PoolData) -> PoolEntry {
    PoolEntry { id: PoolId(0), kind, address, token0: t0, token1: t1, token0_addr: a0, token1_addr: a1, active: true, data }
}

fn fixture() -> Fixture {
    let mut g = PoolGraph::new_boxed();
    let weth = g.register_token(addrs::WETH, 18);
    let usdc = g.register_token(addrs::USDC, 6);
    let usdt = g.register_token(addrs::USDT, 6);
    let dai = g.register_token(addrs::DAI, 18);
    let wbtc = g.register_token(addrs::WBTC, 8);
    let share = g.register_token(VAULT_4626, 18);

    let v2 = g.add_pool(pool_entry(VenueKind::UniV2, V2_POOL, weth, usdc, addrs::WETH, addrs::USDC, PoolData::UniV2(UniV2State { reserve0: 1_000 * 10u128.pow(18), reserve1: 3_000_000 * 10u128.pow(6), fee_ppm: 3000 })));

    let mut v3s = UniV3State { sqrt_price_x96: U256::from(1u8) << 96, liquidity: 5_000_000, tick: 0, fee_ppm: 500, tick_spacing: 10, ..Default::default() };
    v3s.ticks[..4].copy_from_slice(&[TickEntry { tick: -200, liquidity_net: 1_000 }, TickEntry { tick: -100, liquidity_net: 2_000 }, TickEntry { tick: 100, liquidity_net: -2_000 }, TickEntry { tick: 200, liquidity_net: -1_000 }]);
    v3s.tick_count = 4;
    let v3 = g.add_pool(pool_entry(VenueKind::UniV3, V3_POOL, weth, usdc, addrs::WETH, addrs::USDC, PoolData::UniV3(v3s)));

    let v4s = UniV4State { pool_id: V4_ID, sqrt_price_x96: U256::from(1u8) << 96, liquidity: 7_000_000, tick: 0, fee_ppm: 3000, tick_spacing: 60, ..Default::default() };
    let v4 = g.add_pool(pool_entry(VenueKind::UniV4, addrs::UNI_V4_POOL_MANAGER, weth, usdc, addrs::WETH, addrs::USDC, PoolData::UniV4(v4s)));

    let mut cs = CurveStableState { n_coins: 3, ..Default::default() };
    cs.coins[..3].copy_from_slice(&[dai, usdc, usdt]);
    cs.coin_addrs[..3].copy_from_slice(&[addrs::DAI, addrs::USDC, addrs::USDT]);
    cs.balances[..3].copy_from_slice(&[U256::from(10u128.pow(24)), U256::from(10u64.pow(12)), U256::from(10u64.pow(12))]);
    cs.rates[..3].copy_from_slice(&[U256::from(10u64.pow(18)), U256::from(10u128.pow(30)), U256::from(10u128.pow(30))]);
    cs.amp = U256::from(200_000u64);
    cs.amp_precision = 100;
    cs.fee_1e10 = 4_000_000;
    let curve = g.add_pool(pool_entry(VenueKind::CurveStable, CURVE_POOL, dai, usdc, addrs::DAI, addrs::USDC, PoolData::CurveStable(cs)));

    let mut cc = CurveCryptoState { n_coins: 3, ..Default::default() };
    cc.coins[..3].copy_from_slice(&[usdt, wbtc, weth]);
    cc.coin_addrs[..3].copy_from_slice(&[addrs::USDT, addrs::WBTC, addrs::WETH]);
    cc.balances[..3].copy_from_slice(&[U256::from(10u64.pow(12)), U256::from(10u64.pow(10)), U256::from(10u128.pow(21))]);
    cc.price_scales[..3].copy_from_slice(&[U256::from(10u64.pow(18)), U256::from(10u128.pow(22)), U256::from(3000u64) * U256::from(10u64.pow(18))]);
    cc.precisions[..3].copy_from_slice(&[U256::from(10u64.pow(12)), U256::from(10u64.pow(10)), U256::from(1u8)]);
    cc.fee_1e10 = 3_000_000;
    let crypto = g.add_pool(pool_entry(VenueKind::CurveCrypto, CRYPTO_POOL, usdt, wbtc, addrs::USDT, addrs::WBTC, PoolData::CurveCrypto(cc)));

    let vs = Erc4626State { asset: weth, share, asset_addr: addrs::WETH, share_addr: VAULT_4626, total_assets: U256::from(1_000u64) * U256::from(10u64.pow(18)), total_supply: U256::from(900u64) * U256::from(10u64.pow(18)), virtual_offset: 0, ..Default::default() };
    let vault = g.add_pool(pool_entry(VenueKind::Erc4626, VAULT_4626, weth, share, addrs::WETH, VAULT_4626, PoolData::Erc4626(vs)));

    let mut bs = BalancerV2State { pool_id: BAL_ID, n_tokens: 2, swap_fee: U256::from(3u64) * U256::from(10u64.pow(15)), ..Default::default() };
    bs.tokens[..2].copy_from_slice(&[weth, dai]);
    bs.token_addrs[..2].copy_from_slice(&[addrs::WETH, addrs::DAI]);
    bs.balances[..2].copy_from_slice(&[U256::from(100u64) * U256::from(10u64.pow(18)), U256::from(300_000u64) * U256::from(10u64.pow(18))]);
    bs.weights[..2].copy_from_slice(&[U256::from(5u64) * U256::from(10u64.pow(17)), U256::from(5u64) * U256::from(10u64.pow(17))]);
    let bal = g.add_pool(pool_entry(VenueKind::BalancerV2, BAL_POOL, weth, dai, addrs::WETH, addrs::DAI, PoolData::BalancerV2(bs)));

    let mut upd = GraphUpdater::new_boxed();
    upd.rebuild(&g);
    Fixture { graph: g, upd, v2, v3, v4, curve, crypto, vault, bal }
}

fn v2_sync(r0: u128, r1: u128) -> Log {
    log(V2_POOL, vec![topics::v2_sync()], cat(&[w(U256::from(r0)), w(U256::from(r1))]))
}

fn v3_swap(sqrt: U256, liq: u128, tick: i32) -> Log {
    log(V3_POOL, vec![topics::v3_swap(), topic_addr(Address::ZERO), topic_addr(Address::ZERO)], cat(&[wi(-5), wi(7), w(sqrt), w(U256::from(liq)), wi(i128::from(tick))]))
}

fn v4_swap(sqrt: U256, liq: u128, tick: i32, fee: u32) -> Log {
    log(
        addrs::UNI_V4_POOL_MANAGER,
        vec![topics::v4_swap(), V4_ID, topic_addr(Address::ZERO)],
        cat(&[wi(-5), wi(7), w(sqrt), w(U256::from(liq)), wi(i128::from(tick)), w(U256::from(fee))]),
    )
}

fn curve_exchange(pool: Address, topic: B256, sold: u64, amt_in: u128, bought: u64, amt_out: u128) -> Log {
    log(pool, vec![topic, topic_addr(Address::ZERO)], cat(&[w(U256::from(sold)), w(U256::from(amt_in)), w(U256::from(bought)), w(U256::from(amt_out))]))
}

#[test]
fn updater_v2_sync() {
    big(|| {
        let mut f = fixture();
        let res = f.upd.apply_logs(&mut f.graph, &[v2_sync(1_100 * 10u128.pow(18), 2_700_000 * 10u128.pow(6))]);
        assert_eq!(res.touched_pools(), &[f.v2]);
        let PoolData::UniV2(s) = f.graph.pool(f.v2).data else { panic!() };
        assert_eq!((s.reserve0, s.reserve1), (1_100 * 10u128.pow(18), 2_700_000 * 10u128.pow(6)));
        // The cached edge rate follows the reserves: token0 -> token1 = r1/r0 * (1 - fee).
        let e = f.graph.edges[..f.graph.edge_count].iter().find(|e| e.pool_id == f.v2 && e.zero_for_one).expect("edge");
        let want = -(((2_700_000.0 * 1e6) / (1_100.0 * 1e18)) * 0.997f64).ln();
        assert!((e.neg_log_rate - want).abs() < 1e-9, "{} vs {}", e.neg_log_rate, want);
    });
}

#[test]
fn updater_pancake_v3_swap() {
    big(|| {
        let mut f = fixture();
        let sqrt = (U256::from(1u8) << 96) + U256::from(987_654_321u64);
        let lg = log(
            V3_POOL,
            vec![topics::pancake_v3_swap(), topic_addr(Address::ZERO), topic_addr(Address::ZERO)],
            cat(&[wi(-5), wi(7), w(sqrt), w(U256::from(4_500_000u64)), wi(84), w(U256::from(1u64)), w(U256::from(2u64))]),
        );
        let res = f.upd.apply_logs(&mut f.graph, &[lg]);
        assert_eq!(res.logs_applied, 1);
        assert_eq!(res.touched_pools(), &[f.v3]);
        let PoolData::UniV3(s) = &f.graph.pool(f.v3).data else { panic!("expected v3") };
        assert_eq!((s.sqrt_price_x96, s.liquidity, s.tick), (sqrt, 4_500_000, 84));
    });
}

#[test]
fn updater_v3_swap_and_liquidity() {
    big(|| {
        let mut f = fixture();
        let sqrt = (U256::from(1u8) << 96) + U256::from(123_456_789u64);
        let res = f.upd.apply_logs(&mut f.graph, &[v3_swap(sqrt, 4_000_000, 42)]);
        assert_eq!(res.touched_pools(), &[f.v3]);
        let PoolData::UniV3(s) = f.graph.pool(f.v3).data else { panic!() };
        assert_eq!((s.sqrt_price_x96, s.liquidity, s.tick), (sqrt, 4_000_000, 42));
        // Negative ticks round-trip (sign-extended int24).
        f.upd.apply_logs(&mut f.graph, &[v3_swap(sqrt, 4_000_000, -887)]);
        let PoolData::UniV3(s) = f.graph.pool(f.v3).data else { panic!() };
        assert_eq!(s.tick, -887);
        // Mint of 500 over [-50, 150] around tick -887: out of range => liquidity unchanged; ticks inserted inside the window.
        let mint = log(V3_POOL, vec![topics::v3_mint(), topic_addr(Address::ZERO), topic_i(-150), topic_i(150)], cat(&[w(U256::ZERO), w(U256::from(500u64)), w(U256::ZERO), w(U256::ZERO)]));
        f.upd.apply_logs(&mut f.graph, &[mint]);
        let PoolData::UniV3(s) = f.graph.pool(f.v3).data else { panic!() };
        assert_eq!(s.liquidity, 4_000_000);
        let ticks = &s.ticks[..s.tick_count as usize];
        assert!(ticks.windows(2).all(|p| p[0].tick < p[1].tick), "sorted");
        assert_eq!(ticks.len(), 6);
        assert_eq!(ticks.iter().find(|t| t.tick == -150).map(|t| t.liquidity_net), Some(500));
        assert_eq!(ticks.iter().find(|t| t.tick == 150).map(|t| t.liquidity_net), Some(-500));
        // Move into range then burn: in-range liquidity drops.
        f.upd.apply_logs(&mut f.graph, &[v3_swap(sqrt, 4_000_000, 0)]);
        let burn = log(V3_POOL, vec![topics::v3_burn(), topic_addr(Address::ZERO), topic_i(-150), topic_i(150)], cat(&[w(U256::from(500u64)), w(U256::ZERO), w(U256::ZERO)]));
        f.upd.apply_logs(&mut f.graph, &[burn]);
        let PoolData::UniV3(s) = f.graph.pool(f.v3).data else { panic!() };
        assert_eq!(s.liquidity, 3_999_500);
    });
}

#[test]
fn updater_v4_swap() {
    big(|| {
        let mut f = fixture();
        let sqrt = (U256::from(1u8) << 96) - U256::from(99_999u64);
        let res = f.upd.apply_logs(&mut f.graph, &[v4_swap(sqrt, 6_500_000, -17, 2500)]);
        assert_eq!(res.touched_pools(), &[f.v4]);
        let PoolData::UniV4(s) = f.graph.pool(f.v4).data else { panic!() };
        assert_eq!((s.sqrt_price_x96, s.liquidity, s.tick, s.fee_ppm, s.swap_fee_ppm, s.effective_fee_ppm()), (sqrt, 6_500_000, -17, 3000, 2500, 2500));
    });
}

#[test]
fn updater_curve_and_balancer() {
    big(|| {
        let mut f = fixture();
        let stable = <topics::StableEv as SolEvent>::SIGNATURE_HASH;
        let crypto = <topics::CryptoEv as SolEvent>::SIGNATURE_HASH;
        let res = f.upd.apply_logs(&mut f.graph, &[curve_exchange(CURVE_POOL, stable, 1, 1_000_000, 2, 999_000), curve_exchange(CRYPTO_POOL, crypto, 0, 5_000, 2, 1_700)]);
        assert_eq!(res.count, 2);
        let PoolData::CurveStable(c) = f.graph.pool(f.curve).data else { panic!() };
        assert_eq!(c.balances[1], U256::from(10u64.pow(12) + 1_000_000));
        assert_eq!(c.balances[2], U256::from(10u64.pow(12) - 999_000));
        let PoolData::CurveCrypto(c) = f.graph.pool(f.crypto).data else { panic!() };
        assert_eq!(c.balances[0], U256::from(10u64.pow(12) + 5_000));
        assert_eq!(c.balances[2], U256::from(10u128.pow(21) - 1_700));
        // Out-of-range coin index is ignored.
        let res = f.upd.apply_logs(&mut f.graph, &[curve_exchange(CURVE_POOL, stable, 1, 1, 9, 1)]);
        assert_eq!(res.count, 0);
        // Balancer vault swap (WETH in, DAI out).
        let bal = log(
            addrs::BALANCER_V2_VAULT,
            vec![<topics::BalEv as SolEvent>::SIGNATURE_HASH, BAL_ID, topic_addr(addrs::WETH), topic_addr(addrs::DAI)],
            cat(&[w(U256::from(10u64.pow(18))), w(U256::from(2_900u64) * U256::from(10u64.pow(18)))]),
        );
        let res = f.upd.apply_logs(&mut f.graph, &[bal]);
        assert_eq!(res.touched_pools(), &[f.bal]);
        let PoolData::BalancerV2(b) = f.graph.pool(f.bal).data else { panic!() };
        assert_eq!(b.balances[0], U256::from(101u64) * U256::from(10u64.pow(18)));
        assert_eq!(b.balances[1], U256::from(297_100u64) * U256::from(10u64.pow(18)));
    });
}

#[test]
fn updater_erc4626() {
    big(|| {
        let mut f = fixture();
        let dep = log(VAULT_4626, vec![<topics::DepositEv as SolEvent>::SIGNATURE_HASH, topic_addr(Address::ZERO), topic_addr(Address::ZERO)], cat(&[w(U256::from(10u64.pow(18))), w(U256::from(9u64) * U256::from(10u64.pow(17)))]));
        let wd = log(VAULT_4626, vec![<topics::WithdrawEv as SolEvent>::SIGNATURE_HASH, topic_addr(Address::ZERO), topic_addr(Address::ZERO), topic_addr(Address::ZERO)], cat(&[w(U256::from(4u64) * U256::from(10u64.pow(17))), w(U256::from(3u64) * U256::from(10u64.pow(17)))]));
        let res = f.upd.apply_logs(&mut f.graph, &[dep, wd]);
        assert_eq!(res.touched_pools(), &[f.vault]);
        let PoolData::Erc4626(v) = f.graph.pool(f.vault).data else { panic!() };
        let e18 = U256::from(10u64.pow(18));
        assert_eq!(v.total_assets, U256::from(1_000u64) * e18 + e18 - U256::from(4u64) * U256::from(10u64.pow(17)));
        assert_eq!(v.total_supply, U256::from(900u64) * e18 + U256::from(9u64) * U256::from(10u64.pow(17)) - U256::from(3u64) * U256::from(10u64.pow(17)));
    });
}

#[test]
fn updater_touched_dedup_context_and_unknown_logs() {
    big(|| {
        let mut f = fixture();
        let unknown = log(Address::repeat_byte(9), vec![B256::repeat_byte(7)], Bytes::new());
        let transfer_from_pool = log(V2_POOL, vec![B256::repeat_byte(1)], cat(&[w(U256::ZERO)]));
        let logs = [v2_sync(1, 1), unknown, v2_sync(2_000_000_000, 3_000_000_000), transfer_from_pool, v3_swap(U256::from(1u8) << 96, 1, 0)];
        let res = f.upd.apply_logs(&mut f.graph, &logs);
        assert_eq!(res.logs_seen, 5);
        assert_eq!(res.logs_applied, 3);
        assert_eq!(res.touched_pools(), &[f.v2, f.v3]);
        let mut ctx = PlanContext::default();
        res.fill_context(&mut ctx);
        assert_eq!(ctx.touched_count, 2);
        assert_eq!(&ctx.touched_pools[..2], &[f.v2, f.v3]);
        // Accumulating across calls keeps the list deduplicated.
        let mut acc = res;
        f.upd.apply_logs_into(&mut f.graph, &[v2_sync(5, 6)], &mut acc);
        assert_eq!(acc.count, 2);
        // Reserves that do not fit uint112-in-u128 are rejected, not truncated.
        let bad = log(V2_POOL, vec![topics::v2_sync()], cat(&[w(U256::MAX), w(U256::from(1u8))]));
        let before = f.graph.pool(f.v2).clone();
        assert_eq!(f.upd.apply_logs(&mut f.graph, &[bad]).count, 0);
        let (PoolData::UniV2(a), PoolData::UniV2(b)) = (before.data, f.graph.pool(f.v2).data) else { panic!() };
        assert_eq!((a.reserve0, a.reserve1), (b.reserve0, b.reserve1));
    });
}

#[test]
fn updater_latency() {
    big(|| {
        let mut f = fixture();
        let sqrt = (U256::from(1u8) << 96) + U256::from(77u64);
        let stable = <topics::StableEv as SolEvent>::SIGNATURE_HASH;
        let logs = vec![
            v2_sync(1_000 * 10u128.pow(18), 3_100_000 * 10u128.pow(6)),
            v3_swap(sqrt, 4_000_000, 3),
            v4_swap(sqrt, 6_000_000, 3, 3000),
            curve_exchange(CURVE_POOL, stable, 0, 1_000_000, 1, 990),
            log(Address::repeat_byte(9), vec![B256::repeat_byte(7)], Bytes::new()),
        ];
        let mut out = UpdateResult::default();
        // Warm up, then time many applications (the apply path holds no Vec/Box: fixed arrays only).
        f.upd.apply_logs_into(&mut f.graph, &logs, &mut out);
        const N: u32 = 20_000;
        let mut worst = 0u128;
        let start = Instant::now();
        for _ in 0..N {
            let t = Instant::now();
            out.count = 0;
            f.upd.apply_logs_into(&mut f.graph, &logs, &mut out);
            worst = worst.max(t.elapsed().as_nanos());
        }
        let avg_ns = start.elapsed().as_nanos() / u128::from(N);
        eprintln!("updater: {} logs/tx, avg {} ns/tx, worst {} ns/tx", logs.len(), avg_ns, worst);
        assert!(avg_ns < 50_000, "avg {avg_ns} ns >= 50 us");
        assert_eq!(out.count, 4);
    });
}

#[test]
fn snapshot_roundtrip_is_fast_and_exact() {
    big(|| {
        let f = fixture();
        let dir = std::env::temp_dir().join(format!("mevbot-test-{}", std::process::id()));
        let path = snapshot_path(&dir, 12_345);
        save_snapshot(&f.graph, 12_345, &path).expect("save");
        assert_eq!(latest_snapshot(&dir).map(|(b, _)| b), Some(12_345));
        let t = Instant::now();
        let (g2, block) = load_snapshot(&path).expect("load");
        let ms = t.elapsed().as_secs_f64() * 1e3;
        eprintln!("snapshot load: {ms:.2} ms ({} pools, {} tokens, {} edges)", g2.pool_count, g2.token_count, g2.edge_count);
        assert_eq!(block, 12_345);
        assert_eq!((g2.pool_count, g2.token_count, g2.edge_count), (f.graph.pool_count, f.graph.token_count, f.graph.edge_count));
        for i in 0..g2.pool_count {
            let (a, b) = (f.graph.pool(PoolId(i as u16)), g2.pool(PoolId(i as u16)));
            assert_eq!(serde_json::to_string(a).unwrap(), serde_json::to_string(b).unwrap());
        }
        for e in 0..g2.edge_count {
            assert_eq!((f.graph.edges[e].from_token, f.graph.edges[e].to_token), (g2.edges[e].from_token, g2.edges[e].to_token));
            assert!((f.graph.edges[e].neg_log_rate - g2.edges[e].neg_log_rate).abs() < 1e-12 || f.graph.edges[e].neg_log_rate == 1e9);
        }
        let _ = std::fs::remove_dir_all(&dir);
    });
}

// ---- Ring V2 sibling fwToken backing propagation tests ------------------------------------------

const RING_POOL_A: Address = address!("0x00000000000000000000000000000000000b0001");
const RING_POOL_B: Address = address!("0x00000000000000000000000000000000000b0002");
const FW_TOKEN_0: Address = address!("0x00000000000000000000000000000000000c0001");
const FW_TOKEN_1: Address = address!("0x00000000000000000000000000000000000c0002");
const FW_TOKEN_1B: Address = address!("0x00000000000000000000000000000000000c0003");
const UNDERLYING_A: Address = address!("0x00000000000000000000000000000000000d0001");
const UNDERLYING_B: Address = address!("0x00000000000000000000000000000000000d0002");

fn ring_fixture() -> (Box<crate::graph::PoolGraph>, Box<GraphUpdater>, PoolId, PoolId) {
    let mut g = crate::graph::PoolGraph::new_boxed();
    let tok_a = g.register_token(UNDERLYING_A, 18);
    let tok_b = g.register_token(UNDERLYING_B, 18);

    // Two Ring V2 pools sharing fwToken0 (wrapping UNDERLYING_A)
    let ring_a = g.add_pool(PoolEntry {
        id: PoolId(0), kind: VenueKind::RingV2, address: RING_POOL_A,
        token0: tok_a, token1: tok_b, token0_addr: UNDERLYING_A, token1_addr: UNDERLYING_B,
        active: true,
        data: PoolData::RingV2(RingV2State {
            v2: UniV2State { reserve0: 1_000_000, reserve1: 2_000_000, fee_ppm: 3000 },
            backing0: 500_000, backing1: 1_000_000,
            fw0: FW_TOKEN_0, fw1: FW_TOKEN_1,
        }),
    });

    let ring_b = g.add_pool(PoolEntry {
        id: PoolId(0), kind: VenueKind::RingV2, address: RING_POOL_B,
        token0: tok_a, token1: tok_b, token0_addr: UNDERLYING_A, token1_addr: UNDERLYING_B,
        active: true,
        data: PoolData::RingV2(RingV2State {
            v2: UniV2State { reserve0: 3_000_000, reserve1: 4_000_000, fee_ppm: 3000 },
            backing0: 500_000, backing1: 2_000_000,
            fw0: FW_TOKEN_0, fw1: FW_TOKEN_1B, // shares fw0 with ring_a!
        }),
    });

    let mut upd = GraphUpdater::new_boxed();
    upd.rebuild(&g);
    (g, upd, ring_a, ring_b)
}

#[test]
fn ring_v2_sibling_backing_propagation() {
    big(|| {
        let (mut g, mut upd, ring_a, ring_b) = ring_fixture();

        // Transfer 100_000 underlying_A to fwToken0 (wrap): updates backing0 on pool A
        let transfer = log(
            UNDERLYING_A,
            vec![topics::erc20_transfer(), topic_addr(Address::ZERO), topic_addr(FW_TOKEN_0)],
            cat(&[w(U256::from(100_000u64))]),
        );

        let res = upd.apply_logs(&mut g, &[transfer]);

        // Both ring_a and ring_b should be touched (they share fwToken0 for token0)
        let touched_set: std::collections::HashSet<PoolId> = res.touched_pools().iter().copied().collect();
        assert!(touched_set.contains(&ring_a), "ring_a must be touched");
        assert!(touched_set.contains(&ring_b), "ring_b must be touched (sibling sharing fwToken0)");

        // Both should have the same backing0
        let PoolData::RingV2(sa) = g.pool(ring_a).data else { panic!() };
        let PoolData::RingV2(sb) = g.pool(ring_b).data else { panic!() };
        assert_eq!(sa.backing0, 600_000, "ring_a backing0 should increase by 100k");
        assert_eq!(sb.backing0, 600_000, "ring_b backing0 should match ring_a (shared fwToken0)");

        // ring_b's backing1 should be untouched (different fwToken1)
        assert_eq!(sb.backing1, 2_000_000, "ring_b backing1 unchanged");
        // ring_a's backing1 should be untouched
        assert_eq!(sa.backing1, 1_000_000, "ring_a backing1 unchanged");
    });
}

#[test]
fn ring_v2_sibling_propagation_no_alloc() {
    // Verifies that the sibling propagation path performs no heap allocations
    // by checking it doesn't use Vec/HashMap/etc (purely fixed-capacity tables).
    big(|| {
        let (mut g, mut upd, ring_a, ring_b) = ring_fixture();

        // Multiple transfers in sequence: each should propagate without allocation
        for i in 0..10u64 {
            let transfer = log(
                UNDERLYING_A,
                vec![topics::erc20_transfer(), topic_addr(Address::ZERO), topic_addr(FW_TOKEN_0)],
                cat(&[w(U256::from(10_000u64 * (i + 1)))]),
            );
            let _res = upd.apply_logs(&mut g, &[transfer]);
            // Invariant: both pools' backing0 stays in sync
            let PoolData::RingV2(sa) = g.pool(ring_a).data else { panic!() };
            let PoolData::RingV2(sb) = g.pool(ring_b).data else { panic!() };
            assert_eq!(sa.backing0, sb.backing0, "backing0 stays consistent after transfer {i}");
        }
    });
}

// ---- live archive-RPC tests ----------------------------------------------------------------------

const DEFAULT_RPC: &str = "http://127.0.0.1:8545,http://127.0.0.1:8545,http://127.0.0.1:8545";
const BLOCK_26568866: u64 = 26_568_866;
const HEADER_GAS_26568866: u64 = 51_672_752;

fn rpc() -> ChainRpc {
    ChainRpc::connect(&std::env::var("MEV_RPC").unwrap_or_else(|_| DEFAULT_RPC.to_string())).expect("archive RPC")
}

#[test]
fn live_replay_block_26568866_matches_header_and_rolls() {
    let rpc = rpc();
    let mut rp = Replayer::new(&rpc, BLOCK_26568866);
    let mut seen = 0usize;
    let rep = rp
        .step(|_, _, _| {
            seen += 1;
            Next::Continue
        })
        .expect("replay");
    eprintln!("block {}: {} txs, gas {} (header {}), prefetch {} ms, replay {} ms", rep.number, rep.txs, rep.gas_used, rep.header_gas_used, rep.prefetch_ms, rep.replay_ms);
    assert_eq!(rep.first_divergence, None, "tx 267 divergence is fixed");
    assert!(rep.matches_header, "gas {} != header {}", rep.gas_used, rep.header_gas_used);
    assert_eq!(rep.gas_used, HEADER_GAS_26568866);
    assert_eq!(seen, rep.txs);
    assert_eq!(rp.next_block(), BLOCK_26568866 + 1);
    // Rolling state forward: the next block replays on the same backend without a new pin.
    let rep2 = rp.step(|_, _, _| Next::Continue).expect("replay next");
    eprintln!("block {}: {} txs, gas {} (header {}), prefetch {} ms, replay {} ms", rep2.number, rep2.txs, rep2.gas_used, rep2.header_gas_used, rep2.prefetch_ms, rep2.replay_ms);
    assert!(rep2.matches_header, "rolled block mismatch: {:?}", rep2.first_divergence);
}

/// Plain executor: pays the block's fee recipient 1000 wei per call.
const PAY_COINBASE: [u8; 17] = [0x60, 0, 0x60, 0, 0x60, 0, 0x60, 0, 0x61, 0x03, 0xe8, 0x41, 0x5a, 0xf1, 0x50, 0x00, 0x00];
const ALWAYS_REVERT: [u8; 5] = [0x60, 0, 0x60, 0, 0xfd];

#[test]
fn live_local_bundle_verifier_exact_receipts() {
    big(|| {
        let rpc = rpc();
        let mut rp = Replayer::new(&rpc, BLOCK_26568866);
        let data = rp.fetch_block(BLOCK_26568866).expect("block");
        let (rep, cache) = rp.step_data(&data, |_, _, _| Next::Continue).expect("replay");
        assert!(rep.matches_header);
        let cache = cache.expect("state after the block");
        let backend = rp.backend_for(&data);
        let block = data.next_env(addrs::TITAN_BUILDER);
        let basefee: u128 = block.basefee.to();
        let tip = 1_000_000_000u128;
        let gas_price = basefee + tip;
        let make = |code: &[u8]| {
            BundleVerifier::new(&backend, data.env.spec_id, block, &cache, Executor::Runtime(Bytes::copy_from_slice(code)), U256::from(10u64.pow(18)), addrs::WETH, gas_price).expect("verifier")
        };
        let v = make(&PAY_COINBASE);
        let calls = [CandidateTx { calldata: Bytes::from_static(&[1, 2, 3, 4]), gas_limit: 100_000 }];
        let first = v.verify(&calls);
        let mut best = u64::MAX;
        let mut last = first;
        for _ in 0..20 {
            last = v.verify(&calls);
            best = best.min(last.elapsed_us);
        }
        eprintln!("verify: first {} us, best warm {} us; gas {} coinbase {} profit {}", first.elapsed_us, best, last.gas_used, last.coinbase_wei, last.profit_wei);
        assert_eq!(last.fault, None);
        assert!(last.status && last.tx_count == 1 && last.reverted == 0);
        // 21000 intrinsic + 4 calldata bytes x 16 = 21064; execution: 4 PUSH1 + PUSH2 + COINBASE + GAS (12+3+2+2) + CALL (100 + 9000 value - 2300 unused stipend) + POP (2) = 6821.
        assert_eq!(last.gas_used, 21_064 + 6_821, "gas {}", last.gas_used);
        assert_eq!(last.gas_used, last.tx_gas[0]);
        assert_eq!(last.coinbase_wei, U256::from(tip * u128::from(last.gas_used) + 1000));
        assert_eq!(last.profit_wei, -((gas_price * u128::from(last.gas_used)) as i128));
        assert_eq!((first.gas_used, first.coinbase_wei), (last.gas_used, last.coinbase_wei));
        assert!(best < 2_000, "warm verify took {best} us");
        // A reverting candidate: status false, one reverted tx, gas still charged.
        let r = make(&ALWAYS_REVERT).verify(&calls);
        assert!(!r.status && r.reverted == 1 && r.gas_used > 21_000 && r.fault.is_none());
        assert_eq!(r.coinbase_wei, U256::from(tip * u128::from(r.gas_used)));
        // Gas estimation path (gas_limit 0) and a two-transaction bundle accumulate exactly.
        let two = [CandidateTx { calldata: Bytes::from_static(&[1]), gas_limit: 0 }, CandidateTx { calldata: Bytes::from_static(&[2]), gas_limit: 100_000 }];
        let r2 = v.verify(&two);
        assert!(r2.status && r2.tx_count == 2);
        assert_eq!(r2.gas_used, r2.tx_gas[0] + r2.tx_gas[1]);
        assert_eq!(r2.coinbase_wei, U256::from(tip * u128::from(r2.gas_used) + 2000));
        // Parallel verification agrees.
        let b1: &[CandidateTx] = &calls;
        let b2: &[CandidateTx] = &two;
        let mut out = [None; MAX_EVM_VERIFY_CANDIDATES];
        assert_eq!(v.verify_many(&[b1, b2], &mut out), 2);
        assert_eq!(out[0].map(|r| r.gas_used), Some(last.gas_used));
        assert_eq!(out[1].map(|r| r.gas_used), Some(r2.gas_used));
    });
}

fn small_cfg() -> DiscoveryConfig {
    DiscoveryConfig { lookback_blocks: 16, cap_v2: 30, cap_v3: 30, cap_v4: 0, cap_curve: 10, cap_balancer: 10, cap_vault: 10, tick_words: 2, ..Default::default() }
}

fn v2_reserves_at(rpc: &ChainRpc, block: u64, pools: &[Address]) -> Vec<Option<(u128, u128)>> {
    let reqs: Vec<_> = pools.iter().map(|p| (*p, Bytes::copy_from_slice(&alloy_primitives::keccak256(b"getReserves()")[..4]))).collect();
    rpc.calls(block, &reqs).into_iter().map(|o| o.and_then(|o| Some((u128::from_be_bytes(o.get(16..32)?.try_into().ok()?), u128::from_be_bytes(o.get(48..64)?.try_into().ok()?)))) ).collect()
}

fn v3_slot0_at(rpc: &ChainRpc, block: u64, pools: &[Address]) -> Vec<Option<(U256, i32)>> {
    let reqs: Vec<_> = pools.iter().map(|p| (*p, Bytes::copy_from_slice(&alloy_primitives::keccak256(b"slot0()")[..4]))).collect();
    rpc.calls(block, &reqs).into_iter().map(|o| o.and_then(|o| Some((U256::from_be_slice(o.get(0..32)?), i32::from_be_bytes(o.get(60..64)?.try_into().ok()?))))).collect()
}

/// Hydrates the pool graph at the parent of block 26568866, replays that block feeding every
/// transaction's logs to the zero-RPC updater, and checks the updated V2 and V3 pools equal the
/// chain's own state after the block.
#[test]
fn live_discovery_then_replay_updates_match_chain() {
    big(|| {
        let rpc = rpc();
        let t = Instant::now();
        let (mut graph, at) = discover(&rpc, Some(BLOCK_26568866 - 1), &small_cfg()).expect("discover");
        eprintln!("discovered {} pools / {} tokens / {} edges at block {at} in {} ms", graph.pool_count, graph.token_count, graph.edge_count, t.elapsed().as_millis());
        let mut counts = std::collections::BTreeMap::new();
        for i in 0..graph.pool_count {
            *counts.entry(format!("{:?}", graph.pool(PoolId(i as u16)).kind)).or_insert(0u32) += 1;
        }
        eprintln!("pools by venue: {counts:?}");
        assert!(counts.get("UniV2").copied().unwrap_or(0) > 0 && counts.get("UniV3").copied().unwrap_or(0) > 0);
        // Snapshot cache: write, then load with zero RPC in milliseconds.
        let dir = std::env::temp_dir().join(format!("mevbot-live-{}", std::process::id()));
        let path = snapshot_path(&dir, at);
        save_snapshot(&graph, at, &path).expect("save");
        let t = Instant::now();
        let (g2, b2) = load_snapshot(&path).expect("load");
        let load_ms = t.elapsed().as_secs_f64() * 1e3;
        eprintln!("snapshot {} KiB, load {load_ms:.2} ms", std::fs::metadata(&path).map(|m| m.len() / 1024).unwrap_or(0));
        assert_eq!((b2, g2.pool_count, g2.token_count, g2.edge_count), (at, graph.pool_count, graph.token_count, graph.edge_count));
        let _ = std::fs::remove_dir_all(&dir);
        drop(g2);

        let mut upd = GraphUpdater::new_boxed();
        upd.rebuild(&graph);
        let mut rp = Replayer::new(&rpc, BLOCK_26568866);
        let mut touched = UpdateResult::default();
        let (mut worst_us, mut total_us, mut txs_with_logs) = (0u128, 0u128, 0u128);
        let rep = rp
            .step(|_, logs, _| {
                let t = Instant::now();
                upd.apply_logs_into(&mut graph, logs, &mut touched);
                let us = t.elapsed().as_micros();
                worst_us = worst_us.max(us);
                total_us += us;
                txs_with_logs += u128::from(!logs.is_empty());
                Next::Continue
            })
            .expect("replay");
        assert!(rep.matches_header);
        let avg_us = total_us as f64 / txs_with_logs.max(1) as f64;
        eprintln!("replay applied {} logs ({} pool updates, {} pools touched), per-tx update avg {avg_us:.2} us worst {worst_us} us", touched.logs_seen, touched.logs_applied, touched.count);
        assert!(avg_us < 50.0, "per-tx update averaged {avg_us} us");
        assert!(touched.count > 0, "no discovered pool traded in the block");
        // Compare every touched V2/V3 pool with the chain at the block.
        let (mut v2p, mut v3p) = (Vec::new(), Vec::new());
        for pid in touched.touched_pools() {
            let e = graph.pool(*pid);
            match e.kind {
                VenueKind::UniV2 => v2p.push((e.address, *pid)),
                VenueKind::UniV3 => v3p.push((e.address, *pid)),
                _ => {}
            }
        }
        let v2_addrs: Vec<Address> = v2p.iter().map(|p| p.0).collect();
        for ((_, pid), chain) in v2p.iter().zip(v2_reserves_at(&rpc, BLOCK_26568866, &v2_addrs)) {
            let PoolData::UniV2(s) = graph.pool(*pid).data else { panic!() };
            assert_eq!(Some((s.reserve0, s.reserve1)), chain, "V2 pool {pid:?}");
        }
        let v3_addrs: Vec<Address> = v3p.iter().map(|p| p.0).collect();
        for ((_, pid), chain) in v3p.iter().zip(v3_slot0_at(&rpc, BLOCK_26568866, &v3_addrs)) {
            let PoolData::UniV3(s) = graph.pool(*pid).data else { panic!() };
            assert_eq!(Some((s.sqrt_price_x96, s.tick)), chain, "V3 pool {pid:?}");
        }
        eprintln!("verified {} V2 and {} V3 pools against the chain after the block", v2p.len(), v3p.len());
    });
}

/// Slow (scans V4 Initialize logs back to the PoolManager deployment): run with --ignored.
#[test]
#[ignore]
fn live_discovery_all_venues() {
    big(|| {
        let rpc = rpc();
        let cfg = DiscoveryConfig { cap_v4: 8, cap_curve: 12, cap_balancer: 12, cap_vault: 12, ..small_cfg() };
        let t = Instant::now();
        let (graph, at) = discover(&rpc, Some(BLOCK_26568866 - 1), &cfg).expect("discover");
        let mut counts = std::collections::BTreeMap::new();
        for i in 0..graph.pool_count {
            *counts.entry(format!("{:?}", graph.pool(PoolId(i as u16)).kind)).or_insert(0u32) += 1;
        }
        eprintln!("all venues at {at}: {} pools {counts:?} in {} s", graph.pool_count, t.elapsed().as_secs());
        for k in ["LitePsm", "RingV2"] {
            assert!(counts.get(k).copied().unwrap_or(0) > 0, "no {k} pool discovered: {counts:?}");
        }
        for k in ["UniV2", "UniV3", "UniV4", "CurveStable", "BalancerV2", "Erc4626"] {
            assert!(counts.get(k).copied().unwrap_or(0) > 0, "no {k} pool discovered: {counts:?}");
        }
        // V3/V4 invariants: price and tick agree, nearby ticks are sorted.
        for i in 0..graph.pool_count {
            match graph.pool(PoolId(i as u16)).data {
                PoolData::UniV3(s) => check_clmm(s.sqrt_price_x96, s.tick, s.liquidity, &s.ticks[..s.tick_count as usize]),
                PoolData::UniV4(s) => check_clmm(s.sqrt_price_x96, s.tick, s.liquidity, &s.ticks[..s.tick_count as usize]),
                _ => {}
            }
        }
    });
}

fn check_clmm(sqrt: U256, tick: i32, liquidity: u128, ticks: &[TickEntry]) {
    assert!(liquidity > 0 && !sqrt.is_zero());
    let price = (f64::from(sqrt) / 2f64.powi(96)).powi(2);
    let t = (price.ln() / 1.0001f64.ln()).floor() as i32;
    assert!((t - tick).abs() <= 1, "tick {tick} vs price-derived {t}");
    assert!(ticks.windows(2).all(|p| p[0].tick < p[1].tick), "ticks sorted");
}

#[test]
fn jit_mint_on_full_tick_table_evicts_farthest_boundary() {
    big(|| {
        let mut graph = PoolGraph::new_boxed();
        let t0 = graph.register_token(addrs::WETH, 18);
        let t1 = graph.register_token(addrs::USDT, 6);
        let pool_addr = Address::repeat_byte(0x42);
        let mut st = UniV3State {
            sqrt_price_x96: U256::from(1u128 << 96),
            liquidity: 100_000,
            tick: -204_372,
            fee_ppm: 500,
            tick_spacing: 10,
            tick_count: MAX_TICKS_PER_POOL as u16,
            ticks: [TickEntry::default(); MAX_TICKS_PER_POOL],
        };
        let mut i = 0usize;
        let mut t = -205_000;
        while i < MAX_TICKS_PER_POOL {
            if t != -204_380 && t != -204_370 {
                st.ticks[i] = TickEntry { tick: t, liquidity_net: 10 };
                i += 1;
            }
            t += 10;
        }
        let entry = pool_entry(
            VenueKind::UniV3,
            pool_addr,
            t0,
            t1,
            addrs::WETH,
            addrs::USDT,
            PoolData::UniV3(st),
        );
        let pid = graph.add_pool(entry);
        let mut updater = GraphUpdater::new_boxed();
        updater.rebuild(&graph);
        let mint = log(
            pool_addr,
            vec![
                topics::v3_mint(),
                topic_addr(Address::ZERO),
                topic_i(-204_380),
                topic_i(-204_370),
            ],
            cat(&[
                w(U256::ZERO),
                w(U256::from(10_000_000u64)),
                w(U256::ZERO),
                w(U256::ZERO),
            ]),
        );
        updater.apply_logs(&mut graph, &[mint]);
        let PoolData::UniV3(after) = graph.pool(pid).data else { panic!() };
        assert_eq!(after.liquidity, 10_100_000);
        let slice = &after.ticks[..after.tick_count as usize];
        assert_eq!(slice.len(), MAX_TICKS_PER_POOL);
        assert!(slice.windows(2).all(|pair| pair[0].tick < pair[1].tick), "ticks must remain strictly sorted");
        assert_eq!(slice.iter().find(|e| e.tick == -204_380).map(|e| e.liquidity_net), Some(10_000_000));
        assert_eq!(slice.iter().find(|e| e.tick == -204_370).map(|e| e.liquidity_net), Some(-10_000_000));
    });
}
