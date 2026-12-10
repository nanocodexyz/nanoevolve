//! evm2 tests of the Solar-compiled FlashArb executor against Solar-compiled mock venues
//! (contracts/test/Mocks.sol). The mocks are injected as runtime code at the hard-coded mainnet addresses
//! (WETH, Morpho Blue, Balancer Vault, V4 PoolManager) in an in-memory evm2 database; no node, no anvil.
//!
//! The artifacts are built by contracts/build_solar.sh (Solar only, no solc) and checked in under contracts/out.

use super::encode::*;
use crate::limits::addrs::{BALANCER_V2_VAULT, MORPHO_BLUE, UNI_V4_POOL_MANAGER, WETH};
use crate::types::{FlashSource, PlannedRoute, SwapStep, VenueKind};
use alloy_consensus::{TxLegacy, transaction::Recovered};
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, address, hex};
use alloy_sol_types::{SolCall, SolError, sol};
use evm2::{
    BaseEvmTypes, Evm, Precompiles, SpecId, TxResult,
    bytecode::Bytecode,
    env::BlockEnvExt,
    ethereum::{TxEnvelope, ethereum_tx_registry},
    evm::{AccountInfo, InMemoryDB},
};
use serde_json::Value;

const ARB_JSON: &str = include_str!("../../../contracts/out/FlashArb.json");
const MOCKS_JSON: &str = include_str!("../../../contracts/out/Mocks.json");

const DEPLOYER: Address = address!("0x5ea7c4e700000000000000000000000000000001");
const FUNDER: Address = address!("0x5ea7c4e700000000000000000000000000000002");
const STRANGER: Address = address!("0x5ea7c4e700000000000000000000000000000003");
const COINBASE: Address = address!("0x4838b106fce9647bdf1e7877bf73ce8b0bad5f97");
const GAS_LIMIT: u64 = 16_000_000;

sol! {
    function mint(address to, uint256 amount);
    function balanceOf(address who) returns (uint256);
    function allowance(address owner, address spender) returns (uint256);
    function deposit() payable;
    function setRate(bytes32 poolId, uint256 rate);
    function setFlashFee(uint256 fee);
    function setPrice(uint256 price);
    function setAllowance(address owner, address spender, uint256 amount);
    function sync();
    function poke(address target) returns (bool ok, bytes ret);
    function owner() returns (address);
    function onMorphoFlashLoan(uint256 assets, bytes data);
    function unlockCallback(bytes data) returns (bytes);
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes data);
    function receiveFlashLoan(address[] tokens, uint256[] amounts, uint256[] feeAmounts, bytes data);
}

mod pair_init {
    alloy_sol_types::sol! { function init(address t0, address t1); }
}

mod priced_init {
    alloy_sol_types::sol! { function init(address a, address b, uint256 price); }
}

fn e18(n: u64) -> U256 {
    U256::from(n) * U256::from(10u64).pow(U256::from(18u64))
}

fn code_of(v: &Value, field: &str) -> Bytes {
    let s = v[field].as_str().unwrap_or_else(|| panic!("missing {field}"));
    Bytes::from(hex::decode(s.trim_start_matches("0x")).expect("hex"))
}

/// Constant-product output with an ppm fee (the executor's own V2 formula).
fn v2_out(r_in: U256, r_out: U256, x: U256, fee_ppm: u32) -> U256 {
    let m = U256::from(1_000_000u32 - fee_ppm);
    x * m * r_out / (r_in * U256::from(1_000_000u32) + x * m)
}

struct Sim {
    evm: Evm<'static, BaseEvmTypes>,
    mocks: Value,
    arb: Address,
    /// Gas price every transaction pays (0 on the empty chain, the base fee on a fork).
    gas_price: u128,
}

impl Sim {
    fn new() -> Self {
        let mocks: Value = serde_json::from_str(MOCKS_JSON).expect("mocks json");
        let arb_json: Value = serde_json::from_str(ARB_JSON).expect("arb json");
        assert!(code_of(&arb_json, "bytecode").len() > 1000, "FlashArb initcode must be non-trivial");
        let mut db = InMemoryDB::default();
        for who in [DEPLOYER, FUNDER, STRANGER] {
            db.insert_account_info(&who, AccountInfo::default().with_balance(e18(1_000_000)));
        }
        for (at, name) in [(WETH, "MockToken"), (MORPHO_BLUE, "MockMorpho"), (BALANCER_V2_VAULT, "MockBalancerVault"), (UNI_V4_POOL_MANAGER, "MockPoolManager")] {
            let code = code_of(&mocks[name], "deployedBytecode");
            assert!(!code.is_empty(), "{name} has no runtime code");
            db.insert_account_info(&at, AccountInfo::default().with_code(Bytecode::new_legacy(code)));
        }
        let mut block = BlockEnvExt::default();
        block.beneficiary = COINBASE;
        block.number = U256::from(21_000_000u64);
        let spec = SpecId::PRAGUE;
        let evm = Evm::new(spec, block, ethereum_tx_registry(spec), db, Precompiles::base(spec));
        let mut sim = Self { evm, mocks, arb: Address::ZERO, gas_price: 0 };
        sim.arb = sim.deploy_code(DEPLOYER, code_of(&arb_json, "bytecode"));
        // WETH needs ETH behind it for withdrawals; PoolManager and Curve mocks are funded per test.
        sim.ok(FUNDER, WETH, depositCall {}.abi_encode(), e18(1_000));
        sim.ok(DEPLOYER, WETH, mintCall { to: MORPHO_BLUE, amount: e18(1_000) }.abi_encode(), U256::ZERO);
        sim.ok(DEPLOYER, WETH, mintCall { to: BALANCER_V2_VAULT, amount: e18(1_000) }.abi_encode(), U256::ZERO);
        sim
    }

    fn tx(&mut self, from: Address, to: TxKind, input: Bytes, value: U256) -> Recovered<TxEnvelope> {
        let nonce = self.evm.read_account_info(&from).expect("db").map(|a| a.nonce).unwrap_or(0);
        let tx = TxLegacy { chain_id: Some(1), nonce, gas_price: self.gas_price, gas_limit: GAS_LIMIT, to, value, input };
        Recovered::new_unchecked(TxEnvelope::Legacy(tx), from)
    }

    fn send(&mut self, from: Address, to: Address, data: impl Into<Bytes>, value: U256) -> TxResult<BaseEvmTypes> {
        let tx = self.tx(from, TxKind::Call(to), data.into(), value);
        self.evm.transact(&tx).expect("valid tx").commit()
    }

    fn ok(&mut self, from: Address, to: Address, data: impl Into<Bytes>, value: U256) {
        let r = self.send(from, to, data, value);
        assert!(r.status, "call to {to} failed: 0x{}", hex::encode(&r.output));
    }

    fn view(&mut self, to: Address, data: impl Into<Bytes>) -> Bytes {
        let tx = self.tx(STRANGER, TxKind::Call(to), data.into(), U256::ZERO);
        let r = self.evm.call_tx(&tx).expect("valid call");
        assert!(r.status, "view failed: 0x{}", hex::encode(&r.output));
        r.output
    }

    fn deploy_code(&mut self, from: Address, initcode: Bytes) -> Address {
        let tx = self.tx(from, TxKind::Create, initcode, U256::ZERO);
        let r = self.evm.transact(&tx).expect("valid create").commit();
        assert!(r.status, "deploy failed: 0x{}", hex::encode(&r.output));
        r.created_address.expect("created address")
    }

    fn deploy_mock(&mut self, name: &str) -> Address {
        let code = code_of(&self.mocks[name], "bytecode");
        self.deploy_code(DEPLOYER, code)
    }

    fn token(&mut self) -> Address {
        self.deploy_mock("MockToken")
    }

    fn mint(&mut self, token: Address, to: Address, amount: U256) {
        self.ok(DEPLOYER, token, mintCall { to, amount }.abi_encode(), U256::ZERO);
    }

    fn bal(&mut self, token: Address, who: Address) -> U256 {
        let out = self.view(token, balanceOfCall { who }.abi_encode());
        U256::from_be_slice(&out)
    }

    fn eth(&mut self, who: Address) -> U256 {
        self.evm.read_account_info(&who).expect("db").map(|a| a.balance).unwrap_or_default()
    }

    fn v2_pair(&mut self, a: Address, b: Address, ra: U256, rb: U256) -> Address {
        let p = self.deploy_mock("MockV2Pair");
        self.ok(DEPLOYER, p, pair_init::initCall { t0: a, t1: b }.abi_encode(), U256::ZERO);
        self.mint(a, p, ra);
        self.mint(b, p, rb);
        self.ok(DEPLOYER, p, syncCall {}.abi_encode(), U256::ZERO);
        p
    }

    /// V3 pool, vault, curve: init(a, b, price) and fund both coins (address(0) is ETH).
    fn priced(&mut self, name: &str, a: Address, b: Address, price: U256, fund: U256) -> Address {
        let p = self.deploy_mock(name);
        self.ok(DEPLOYER, p, priced_init::initCall { a, b, price }.abi_encode(), U256::ZERO);
        for c in [a, b] {
            if c == Address::ZERO {
                self.ok(FUNDER, p, Bytes::new(), e18(1_000));
            } else {
                self.mint(c, p, fund);
            }
        }
        p
    }

    fn fund_pool_manager(&mut self, price: U256, token: Address) {
        self.ok(DEPLOYER, UNI_V4_POOL_MANAGER, setPriceCall { price }.abi_encode(), U256::ZERO);
        self.mint(token, UNI_V4_POOL_MANAGER, e18(1_000_000_000));
        self.ok(FUNDER, UNI_V4_POOL_MANAGER, Bytes::new(), e18(1_000));
    }

    fn run(&mut self, route: &PlannedRoute) -> TxResult<BaseEvmTypes> {
        self.send(DEPLOYER, self.arb, encode_execute_and_bid(route), U256::ZERO)
    }

    fn run_ok(&mut self, route: &PlannedRoute) -> TxResult<BaseEvmTypes> {
        let r = self.run(route);
        assert!(r.status, "executeAndBid reverted: 0x{}", hex::encode(&r.output));
        r
    }
}

fn step(kind: VenueKind, pool: Address, token_in: Address, token_out: Address) -> SwapStep {
    SwapStep { kind, pool, token_in, token_out, ..SwapStep::default() }
}

fn route(source: FlashSource, amount_in: U256, bid_bps: u16, steps: &[SwapStep]) -> PlannedRoute {
    let mut r = PlannedRoute { flash_source: source, flash_token: WETH, amount_in, bid_bps, min_profit: U256::from(1), ..PlannedRoute::default() };
    r.step_count = steps.len();
    r.steps[..steps.len()].copy_from_slice(steps);
    r
}

fn selector(r: &TxResult<BaseEvmTypes>) -> [u8; 4] {
    assert!(!r.status, "expected a revert");
    r.output[..4].try_into().expect("revert data has a selector")
}

/// Common V2 -> V3 two-pool arbitrage setup: W/U pair at 2000 U per W, V3 at 1900 U per W.
struct TwoPool {
    sim: Sim,
    u: Address,
    pair: Address,
    v3: Address,
}

const V2_FEE: u32 = 3000;

fn two_pool() -> TwoPool {
    let mut sim = Sim::new();
    let u = sim.token();
    let pair = sim.v2_pair(WETH, u, e18(1_000), e18(2_000_000));
    let v3 = sim.priced("MockV3Pool", WETH, u, e18(1_900), e18(1_000_000));
    TwoPool { sim, u, pair, v3 }
}

impl TwoPool {
    fn steps(&self) -> [SwapStep; 2] {
        let mut s0 = step(VenueKind::UniV2, self.pair, WETH, self.u);
        s0.zero_for_one = true;
        s0.fee = V2_FEE;
        let mut s1 = step(VenueKind::UniV3, self.v3, self.u, WETH);
        s1.zero_for_one = false;
        s1.fee = 500;
        [s0, s1]
    }
}

#[test]
fn deploys_with_owner_and_nonempty_runtime() {
    let mut sim = Sim::new();
    let out = sim.view(sim.arb, ownerCall {}.abi_encode());
    assert_eq!(Address::from_slice(&out[12..32]), DEPLOYER);
    let code = sim.evm.read_account_info(&sim.arb).unwrap().unwrap();
    assert!(code.code_hash != alloy_primitives::KECCAK256_EMPTY);
}

#[test]
fn morpho_flash_v2_v3_pays_bid_and_owner() {
    let mut t = two_pool();
    let amount = e18(10);
    let s = t.steps();
    let o1 = v2_out(e18(1_000), e18(2_000_000), amount, V2_FEE);
    let o2 = o1 * e18(1) / e18(1_900);
    assert!(o2 > amount, "scenario must be profitable");
    let profit = o2 - amount;
    let bid = profit * U256::from(8500) / U256::from(10_000);

    let morpho_before = t.sim.bal(WETH, MORPHO_BLUE);
    let r = t.sim.run_ok(&route(FlashSource::MorphoBlue, amount, 8500, &s));
    println!("morpho V2->V3 gas used: {}", r.total_gas_spent);

    assert_eq!(t.sim.bal(WETH, DEPLOYER), profit - bid, "owner net profit");
    assert_eq!(t.sim.eth(COINBASE), bid, "builder bid in ETH");
    assert_eq!(t.sim.bal(WETH, MORPHO_BLUE), morpho_before, "morpho repaid exactly");
    assert_eq!(t.sim.bal(WETH, t.sim.arb), U256::ZERO);
    assert_eq!(t.sim.bal(t.u, t.sim.arb), U256::ZERO);
    assert_eq!(t.sim.eth(t.sim.arb), U256::ZERO);
}

#[test]
fn balancer_flash_zero_fee_and_fee_is_owed() {
    let mut t = two_pool();
    let s = t.steps();
    let amount = e18(10);
    let o1 = v2_out(e18(1_000), e18(2_000_000), amount, V2_FEE);
    let profit = o1 * e18(1) / e18(1_900) - amount;
    let _ = t.sim.run_ok(&route(FlashSource::BalancerV2, amount, 0, &s));
    assert_eq!(t.sim.bal(WETH, DEPLOYER), profit, "no bid: all profit to owner");
    assert_eq!(t.sim.eth(COINBASE), U256::ZERO);

    // A flashloan fee (not charged on mainnet today) is deducted from the profit, never ignored.
    let mut t = two_pool();
    let s = t.steps();
    let fee = e18(1) / U256::from(100);
    t.sim.ok(DEPLOYER, BALANCER_V2_VAULT, setFlashFeeCall { fee }.abi_encode(), U256::ZERO);
    let _ = t.sim.run_ok(&route(FlashSource::BalancerV2, amount, 0, &s));
    assert_eq!(t.sim.bal(WETH, DEPLOYER), profit - fee);
    // And a fee larger than the profit reverts.
    let mut t = two_pool();
    let s = t.steps();
    t.sim.ok(DEPLOYER, BALANCER_V2_VAULT, setFlashFeeCall { fee: e18(5) }.abi_encode(), U256::ZERO);
    let r = t.sim.run(&route(FlashSource::BalancerV2, amount, 0, &s));
    assert_eq!(selector(&r), InsufficientProfit::SELECTOR);
}

#[test]
fn v4_native_curve_4626_balancer_cycle() {
    let mut sim = Sim::new();
    let (u, d, sdai) = (sim.token(), sim.token(), sim.token());
    // V4 pool ETH/U at 2000 U per ETH.
    sim.fund_pool_manager(e18(2_000), u);
    let pool_id = v4_pool_id(Address::ZERO, u, 500, 10, Address::ZERO);
    let mut s0 = step(VenueKind::UniV4, UNI_V4_POOL_MANAGER, WETH, u);
    s0.pool_id = pool_id;
    s0.fee = 500;
    s0.tick_spacing = 10;
    s0.flags = FLAG_NATIVE;
    // Curve stable int128: U -> D at 1.001.
    let curve = sim.priced("MockCurve", u, d, e18(1) * U256::from(1001) / U256::from(1000), e18(10_000_000));
    let mut s1 = step(VenueKind::CurveStable, curve, u, d);
    s1.curve_i = 0;
    s1.curve_j = 1;
    // ERC-4626: deposit D for sDAI at 1.05.
    let vault = sim.priced("MockVault4626", d, sdai, e18(105) / U256::from(100), e18(10_000_000));
    let mut s2 = step(VenueKind::Erc4626, vault, d, sdai);
    s2.zero_for_one = true;
    // Balancer: sDAI -> WETH.
    let bpool = B256::repeat_byte(0xb1);
    let rate = U256::from(530_000_000_000_000u64);
    sim.ok(DEPLOYER, BALANCER_V2_VAULT, setRateCall { poolId: bpool, rate }.abi_encode(), U256::ZERO);
    let mut s3 = step(VenueKind::BalancerV2, Address::ZERO, sdai, WETH);
    s3.pool_id = bpool;

    let amount = e18(10);
    let o0 = amount * e18(2_000) / e18(1);
    let o1 = o0 * (e18(1) * U256::from(1001) / U256::from(1000)) / e18(1);
    let o2 = o1 * e18(1) / (e18(105) / U256::from(100));
    let o3 = o2 * rate / e18(1);
    let profit = o3 - amount;
    let bid = profit * U256::from(9000) / U256::from(10_000);

    let pm_eth = sim.eth(UNI_V4_POOL_MANAGER);
    // Morpho funds the loan: Balancer's vault is non-reentrant on mainnet, so a route that swaps on a Balancer pool
    // must not borrow from the same vault.
    let r = sim.run_ok(&route(FlashSource::MorphoBlue, amount, 9000, &[s0, s1, s2, s3]));
    println!("morpho V4+curve+4626+balancer gas used: {}", r.total_gas_spent);
    assert_eq!(sim.bal(WETH, DEPLOYER), profit - bid);
    assert_eq!(sim.eth(COINBASE), bid);
    assert_eq!(sim.eth(UNI_V4_POOL_MANAGER), pm_eth + amount, "V4 got the native ETH");
    assert_eq!(sim.bal(WETH, sim.arb), U256::ZERO);
    assert_eq!(sim.eth(sim.arb), U256::ZERO);
}

#[test]
fn curve_native_in_4626_redeem_and_v4_native_out() {
    let mut sim = Sim::new();
    let (u, steth) = (sim.token(), sim.token());
    // Curve stable ETH <-> stETH at 1:1, ETH is coin 0 (flags bit2, int128 indices).
    let curve = sim.priced("MockCurve", Address::ZERO, steth, e18(1), e18(1_000));
    let mut s0 = step(VenueKind::CurveStable, curve, WETH, steth);
    s0.flags = FLAG_NATIVE;
    s0.curve_i = 0;
    s0.curve_j = 1;
    // ERC-4626 redeem: stETH shares are worth 2010 U each.
    let vault = sim.priced("MockVault4626", u, steth, e18(2_010), e18(10_000_000));
    let mut s1 = step(VenueKind::Erc4626, vault, steth, u);
    s1.zero_for_one = false;
    // V4: U -> ETH (currency1 -> currency0) at 2000 U per ETH, native out wrapped back to WETH.
    sim.fund_pool_manager(e18(2_000), u);
    let mut s2 = step(VenueKind::UniV4, UNI_V4_POOL_MANAGER, u, WETH);
    s2.zero_for_one = false;
    s2.pool_id = v4_pool_id(Address::ZERO, u, 3000, 60, Address::ZERO);
    s2.fee = 3000;
    s2.tick_spacing = 60;
    s2.flags = FLAG_NATIVE;

    let amount = e18(10);
    let profit = amount * e18(2_010) / e18(1) * e18(1) / e18(2_000) - amount;
    let r = sim.run_ok(&route(FlashSource::MorphoBlue, amount, 0, &[s0, s1, s2]));
    println!("morpho curve-native+4626-redeem+V4-native-out gas used: {}", r.total_gas_spent);
    assert_eq!(sim.bal(WETH, DEPLOYER), profit);
    assert_eq!(sim.eth(sim.arb), U256::ZERO);
    assert_eq!(sim.bal(WETH, sim.arb), U256::ZERO);
    assert_eq!(sim.eth(curve), e18(1_000) + amount, "curve received native ETH");
}

#[test]
fn curve_crypto_native_uint_underlying_and_usdt_approve_reset() {
    let mut sim = Sim::new();
    let (u, share) = (sim.token(), sim.token());
    let usdt = sim.deploy_mock("MockUSDT");
    // CryptoSwap with use_eth: ETH (coin 0) -> U at 2010.
    let crypto = sim.priced("MockCurve", Address::ZERO, u, e18(2_010), e18(1_000_000));
    let mut s0 = step(VenueKind::CurveCrypto, crypto, WETH, u);
    s0.flags = FLAG_NATIVE;
    s0.curve_i = 0;
    s0.curve_j = 1;
    // StableSwap-NG style: uint256 indices + underlying, U -> USDT at 1.
    let stable = sim.deploy_mock("MockCurve");
    sim.ok(DEPLOYER, stable, priced_init::initCall { a: u, b: usdt, price: e18(1) }.abi_encode(), U256::ZERO);
    sim.mint(u, stable, e18(1_000_000));
    sim.ok(DEPLOYER, usdt, mintCall { to: stable, amount: e18(10_000_000) }.abi_encode(), U256::ZERO);
    let mut s1 = step(VenueKind::CurveStable, stable, u, usdt);
    s1.flags = FLAG_UNDERLYING | FLAG_UINT_INDEX;
    s1.curve_i = 0;
    s1.curve_j = 1;
    // 4626 deposit of USDT (approve resets a stale allowance first): USDT -> share at 1.02.
    let vault = sim.priced("MockVault4626", usdt, share, e18(102) / U256::from(100), e18(1));
    let mut s2 = step(VenueKind::Erc4626, vault, usdt, share);
    s2.zero_for_one = true;
    sim.ok(DEPLOYER, usdt, setAllowanceCall { owner: sim.arb, spender: vault, amount: U256::from(1) }.abi_encode(), U256::ZERO);
    // Balancer: share -> WETH.
    let bpool = B256::repeat_byte(0xb2);
    let rate = U256::from(510_000_000_000_000u64);
    sim.ok(DEPLOYER, BALANCER_V2_VAULT, setRateCall { poolId: bpool, rate }.abi_encode(), U256::ZERO);
    let mut s3 = step(VenueKind::BalancerV2, Address::ZERO, share, WETH);
    s3.pool_id = bpool;

    let amount = e18(10);
    let o0 = amount * e18(2_010) / e18(1);
    let o2 = o0 * e18(1) / (e18(102) / U256::from(100));
    let o3 = o2 * rate / e18(1);
    assert!(o3 > amount);
    let profit = o3 - amount;
    let _ = sim.run_ok(&route(FlashSource::MorphoBlue, amount, 0, &[s0, s1, s2, s3]));
    assert_eq!(sim.bal(WETH, DEPLOYER), profit);
    assert_eq!(sim.eth(sim.arb), U256::ZERO);
    let a = sim.view(usdt, allowanceCall { owner: sim.arb, spender: vault }.abi_encode());
    assert!(U256::from_be_slice(&a) >= U256::MAX - o0, "persistent max-approval reset stale USDT allowance and retained max");
}

#[test]
fn multi_cycle_stacking_accounts_held_and_carry() {
    let mut t = two_pool();
    let mut s = t.steps().to_vec();
    // Second sub-cycle starts from 5 WETH taken out of what the first one returned.
    let cycle2 = t.steps();
    let mut c2 = cycle2.to_vec();
    c2[0].amount_override = e18(5);
    s.append(&mut c2);

    // Model: V2 reserves move after cycle 1, V3 is a fixed price.
    let (mut r_w, mut r_u) = (e18(1_000), e18(2_000_000));
    let amount = e18(10);
    let o1 = v2_out(r_w, r_u, amount, V2_FEE);
    r_w += amount;
    r_u -= o1;
    let w1 = o1 * e18(1) / e18(1_900);
    let held = w1 - e18(5);
    let o2 = v2_out(r_w, r_u, e18(5), V2_FEE);
    let w2 = o2 * e18(1) / e18(1_900);
    let final_amount = w2 + held;
    assert!(final_amount > amount);
    let profit = final_amount - amount;

    let _ = t.sim.run_ok(&route(FlashSource::MorphoBlue, amount, 0, &s));
    assert_eq!(t.sim.bal(WETH, DEPLOYER), profit);
    assert_eq!(t.sim.bal(WETH, t.sim.arb), U256::ZERO);
    assert_eq!(t.sim.bal(t.u, t.sim.arb), U256::ZERO);

    // An override larger than what is held is rejected.
    let mut t = two_pool();
    let mut s = t.steps().to_vec();
    let mut c2 = t.steps().to_vec();
    c2[0].amount_override = e18(500);
    s.append(&mut c2);
    let r = t.sim.run(&route(FlashSource::MorphoBlue, amount, 0, &s));
    assert_eq!(selector(&r), BadStep::SELECTOR);
    assert_eq!(BadStep::abi_decode(&r.output).unwrap().index, U256::from(2));
}

#[test]
fn settlement_and_input_validation_reverts() {
    let mut t = two_pool();
    let s = t.steps();
    let amount = e18(10);

    // minProfit above the available profit.
    let mut rt = route(FlashSource::MorphoBlue, amount, 0, &s);
    rt.min_profit = e18(100);
    let r = t.sim.run(&rt);
    assert_eq!(selector(&r), InsufficientProfit::SELECTOR);
    let err = InsufficientProfit::abi_decode(&r.output).unwrap();
    assert_eq!(err.owed, amount);
    assert!(err.finalAmount > amount && err.minProfit == e18(100));

    // minProfit is checked against what is left after the bid.
    let o1 = v2_out(e18(1_000), e18(2_000_000), amount, V2_FEE);
    let profit = o1 * e18(1) / e18(1_900) - amount;
    let mut rt = route(FlashSource::MorphoBlue, amount, 5000, &s);
    rt.min_profit = profit * U256::from(6) / U256::from(10);
    assert_eq!(selector(&t.sim.run(&rt)), InsufficientProfit::SELECTOR);
    rt.min_profit = profit * U256::from(4) / U256::from(10);
    let _ = t.sim.run_ok(&rt);

    // Raw calls: bid above 100%, a bid on a non-WETH token, an unknown venue kind, bad flash source, empty route.
    let mut t = two_pool();
    let raw = |flash_source: u8, token: Address, bid: u64, steps: Vec<Step>| {
        executeAndBidCall { flashSource: flash_source, token, amountIn: amount, minProfit: U256::ZERO, bidBps: U256::from(bid), steps }.abi_encode()
    };
    let good: Vec<Step> = t.steps().iter().map(to_abi_step).collect();
    let arb = t.sim.arb;
    let r = t.sim.send(DEPLOYER, arb, raw(0, WETH, 10_001, good.clone()), U256::ZERO);
    assert_eq!(selector(&r), BadBid::SELECTOR);
    let r = t.sim.send(DEPLOYER, arb, raw(0, t.u, 1, good.clone()), U256::ZERO);
    assert_eq!(selector(&r), BadBid::SELECTOR);
    let mut bad_kind = good.clone();
    bad_kind[1].kind = 10;
    let r = t.sim.send(DEPLOYER, arb, raw(0, WETH, 0, bad_kind), U256::ZERO);
    assert_eq!(selector(&r), UnknownKind::SELECTOR);
    let r = t.sim.send(DEPLOYER, arb, raw(7, WETH, 0, good.clone()), U256::ZERO);
    assert_eq!(selector(&r), BadRoute::SELECTOR);
    let r = t.sim.send(DEPLOYER, arb, raw(0, WETH, 0, vec![]), U256::ZERO);
    assert_eq!(selector(&r), BadRoute::SELECTOR);
    let too_many = vec![good[0].clone(); 257];
    let r = t.sim.send(DEPLOYER, arb, raw(0, WETH, 0, too_many), U256::ZERO);
    assert_eq!(selector(&r), BadRoute::SELECTOR);
}

#[test]
fn v4_pool_id_mismatch_reverts() {
    let mut sim = Sim::new();
    let u = sim.token();
    sim.fund_pool_manager(e18(2_000), u);
    let mut s0 = step(VenueKind::UniV4, UNI_V4_POOL_MANAGER, WETH, u);
    s0.pool_id = B256::repeat_byte(0x44);
    s0.fee = 500;
    s0.tick_spacing = 10;
    s0.flags = FLAG_NATIVE;
    let r = sim.run(&route(FlashSource::MorphoBlue, e18(1), 0, &[s0]));
    assert_eq!(selector(&r), V4PoolMismatch::SELECTOR);
}

#[test]
fn only_owner_and_only_the_expected_callers() {
    let mut t = two_pool();
    let arb = t.sim.arb;
    let s = t.steps();
    let rt = route(FlashSource::MorphoBlue, e18(10), 0, &s);

    // Non-owner cannot execute or rescue.
    let r = t.sim.send(STRANGER, arb, encode_execute_and_bid(&rt), U256::ZERO);
    assert_eq!(selector(&r), NotOwner::SELECTOR);
    let r = t.sim.send(STRANGER, arb, rescueCall { token: WETH, to: STRANGER, amount: U256::ZERO }.abi_encode(), U256::ZERO);
    assert_eq!(selector(&r), NotOwner::SELECTOR);

    // Callbacks from anyone but the lender / pool / manager revert.
    let r = t.sim.send(STRANGER, arb, onMorphoFlashLoanCall { assets: U256::ZERO, data: Bytes::new() }.abi_encode(), U256::ZERO);
    assert_eq!(selector(&r), BadCaller::SELECTOR);
    let r = t.sim.send(STRANGER, arb, receiveFlashLoanCall { tokens: vec![], amounts: vec![], feeAmounts: vec![], data: Bytes::new() }.abi_encode(), U256::ZERO);
    assert_eq!(selector(&r), BadCaller::SELECTOR);
    let r = t.sim.send(STRANGER, arb, unlockCallbackCall { data: Bytes::new() }.abi_encode(), U256::ZERO);
    assert_eq!(selector(&r), BadCaller::SELECTOR);
    let r = t.sim.send(STRANGER, arb, uniswapV3SwapCallbackCall { amount0Delta: alloy_primitives::I256::try_from(1).unwrap(), amount1Delta: alloy_primitives::I256::ZERO, data: Bytes::new() }.abi_encode(), U256::ZERO);
    assert_eq!(selector(&r), BadCaller::SELECTOR);
    // A V3 pool that is not mid-swap calls the callback: refused (nothing is expected).
    let v3 = t.v3;
    let out = t.sim.send(DEPLOYER, v3, pokeCall { target: arb }.abi_encode(), U256::ZERO);
    assert!(out.status);
    let poked = pokeCall::abi_decode_returns(&out.output).unwrap();
    assert!(!poked.ok);
    assert_eq!(poked.ret[..4], BadCaller::SELECTOR);
    // Stray ETH is refused outside a flashloan.
    let r = t.sim.send(STRANGER, arb, Bytes::new(), U256::from(1));
    assert_eq!(selector(&r), BadCaller::SELECTOR);

    // Owner can rescue tokens.
    t.sim.mint(WETH, arb, e18(3));
    t.sim.ok(DEPLOYER, arb, rescueCall { token: WETH, to: STRANGER, amount: e18(3) }.abi_encode(), U256::ZERO);
    assert_eq!(t.sim.bal(WETH, STRANGER), e18(3));
    assert_eq!(t.sim.bal(WETH, arb), U256::ZERO);
}

#[test]
fn v2_arbitrage_with_wrong_pool_state_reverts_atomically() {
    // The V3 price moved against us: the route ends below the loan and everything reverts.
    let mut t = two_pool();
    let amount = e18(10);
    t.sim.ok(DEPLOYER, t.v3, priced_init::initCall { a: WETH, b: t.u, price: e18(2_100) }.abi_encode(), U256::ZERO);
    let s = t.steps();
    let morpho_before = t.sim.bal(WETH, MORPHO_BLUE);
    let r = t.sim.run(&route(FlashSource::MorphoBlue, amount, 8500, &s));
    assert_eq!(selector(&r), InsufficientProfit::SELECTOR);
    assert_eq!(t.sim.bal(WETH, MORPHO_BLUE), morpho_before);
    assert_eq!(t.sim.bal(WETH, DEPLOYER), U256::ZERO);
    assert_eq!(t.sim.eth(COINBASE), U256::ZERO);
    // The executor still works afterwards (its guards were rolled back with the revert).
    t.sim.ok(DEPLOYER, t.v3, priced_init::initCall { a: WETH, b: t.u, price: e18(1_900) }.abi_encode(), U256::ZERO);
    let _ = t.sim.run_ok(&route(FlashSource::MorphoBlue, amount, 8500, &s));
}

// ---------------------------------------------------------------------------------------------------------------
// Fork tests: the real mainnet venues, forked over RPC (evm2 forking backend; no anvil). They need an archive node,
// so they are ignored by default:  MEV_FORK_RPC=<url> cargo test --release --lib venues::evm_tests -- --ignored
// ---------------------------------------------------------------------------------------------------------------

mod fork {
    use super::*;
    use crate::fork::{BlockchainDb, BlockchainDbMeta, SharedBackend, fork_env};
    use alloy_eips::BlockId;
    use alloy_provider::{Provider, RootProvider, network::Ethereum};
    use alloy_rpc_client::RpcClient;
    use evm2::evm::{CacheDB, DbRef};

    const USDC: Address = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    const USDT: Address = address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");
    const DAI: Address = address!("0x6B175474E89094C44Da98b954EedeAC495271d0F");
    const STETH: Address = address!("0xae7ab96520DE3A18E5e111B5EaAb095312D7fE84");
    const SDAI: Address = address!("0x83F20F44975D03b1b09e64809B757c47f942BEeA");
    const V2_USDC_WETH: Address = address!("0xB4e16d0168e52d35CaCD2c6185b44281Ec28C9Dc");
    const V3_USDC_WETH_500: Address = address!("0x88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640");
    const V3_DAI_WETH_3000: Address = address!("0xC2e9F25Be6257c210d7Adf0D4Cd6E3E881ba25f8");
    const V3_USDT_WETH_500: Address = address!("0x11b815efB8f581194ae79006d24E0d814B7697F6");
    const CURVE_3POOL: Address = address!("0xbEbc44782C7dB0a1A60Cb6fe97d0b483032FF1C7");
    const CURVE_STETH: Address = address!("0xDC24316b9AE028F1497c275EB9192a3Ea0f67022");
    const CURVE_TRICRYPTO2: Address = address!("0xD51a44d3FaE010294C616388b506AcdA1bfAAE46");
    const BAL: Address = address!("0xba100000625a3754423978a60c9317c58a424e3D");
    /// Balancer 80BAL/20WETH weighted pool.
    const BAL_BAL_WETH: B256 = alloy_primitives::b256!("0x5c6ee304399dbdb9c8ef030ab642b10820db8f56000200000000000000000014");

    fn fork_sim() -> Option<Sim> {
        fork_sim_with(&[])
    }

    /// The fork simulator with storage slots overridden before the first transaction (address, slot, value).
    fn fork_sim_with(overrides: &[(Address, U256, U256)]) -> Option<Sim> {
        let Ok(url) = std::env::var("MEV_FORK_RPC") else {
            eprintln!("MEV_FORK_RPC is not set: skipping the fork test");
            return None;
        };
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("runtime");
        let provider = RootProvider::<Ethereum>::new(RpcClient::builder().http(url.parse().expect("url")));
        let head = rt.block_on(provider.get_block_number()).expect("head");
        let (env, _) = rt.block_on(fork_env(&provider, BlockId::number(std::env::var("MEV_FORK_BLOCK").ok().and_then(|b| b.parse().ok()).unwrap_or(head - 3)))).expect("fork env");
        let meta = BlockchainDbMeta::new(1, env.block_number).with_block_hash(env.block_hash).with_url(&url);
        let backend = SharedBackend::spawn_backend_thread(provider, BlockchainDb::new(meta, None), Some(BlockId::hash(env.block_hash)));
        let mut db = CacheDB::new(DbRef::new(backend));
        db.insert_account_info(&DEPLOYER, AccountInfo::default().with_balance(e18(1_000)));
        db.insert_account_info(&STRANGER, AccountInfo::default().with_balance(e18(1_000)));
        for (at, slot, value) in overrides {
            db.insert_account_storage(at, slot, value);
        }
        let mut block = env.block;
        block.beneficiary = COINBASE;
        let evm = Evm::new(env.spec_id, block, ethereum_tx_registry(env.spec_id), db, Precompiles::base(env.spec_id));
        let arb_json: Value = serde_json::from_str(ARB_JSON).expect("arb json");
        let gas_price: u128 = block.basefee.to();
        let mut sim = Sim { evm, mocks: Value::Null, arb: Address::ZERO, gas_price };
        sim.arb = sim.deploy_code(DEPLOYER, code_of(&arb_json, "bytecode"));
        drop(rt);
        Some(sim)
    }

    fn dir(a: Address, b: Address) -> bool {
        a < b
    }

    fn v2(pool: Address, a: Address, b: Address) -> SwapStep {
        SwapStep { fee: 3000, zero_for_one: dir(a, b), ..step(VenueKind::UniV2, pool, a, b) }
    }

    fn v3(pool: Address, a: Address, b: Address) -> SwapStep {
        SwapStep { zero_for_one: dir(a, b), ..step(VenueKind::UniV3, pool, a, b) }
    }

    /// Runs the route with an unreachable minProfit: reaching InsufficientProfit means every leg executed on the
    /// real contracts and settlement was evaluated. Returns the route's output for one WETH of input.
    fn settles(sim: &mut Sim, what: &str, source: FlashSource, steps: &[SwapStep]) -> U256 {
        let out = final_amount(sim, what, source, steps);
        assert!(out > e18(97) / U256::from(100) && out < e18(103) / U256::from(100), "{what}: implausible output {out}");
        out
    }

    /// Like [`settles`] without the plausibility band: the exact WETH the route ends with for one WETH in.
    fn final_amount(sim: &mut Sim, what: &str, source: FlashSource, steps: &[SwapStep]) -> U256 {
        let mut rt = route(source, e18(1), 0, steps);
        rt.min_profit = e18(1_000);
        let r = sim.run(&rt);
        assert!(!r.status, "{what}: cannot succeed with a huge minProfit");
        assert_eq!(selector(&r), InsufficientProfit::SELECTOR, "{what}: reverted before settlement: 0x{}", hex::encode(&r.output));
        let err = InsufficientProfit::abi_decode(&r.output).expect("decode");
        println!("{what}: out for 1 WETH = {} wei, gas {}", err.finalAmount, r.total_gas_spent);
        assert_eq!(err.owed, e18(1));
        err.finalAmount
    }

    #[test]
    #[ignore = "needs an archive node (MEV_FORK_RPC)"]
    fn real_v2_v3_morpho_and_balancer_flash() {
        let Some(mut sim) = fork_sim() else { return };
        let steps = [v2(V2_USDC_WETH, WETH, USDC), v3(V3_USDC_WETH_500, USDC, WETH)];
        settles(&mut sim, "V2->V3 via Morpho", FlashSource::MorphoBlue, &steps);
        settles(&mut sim, "V2->V3 via Balancer", FlashSource::BalancerV2, &steps);
    }

    #[test]
    #[ignore = "needs an archive node (MEV_FORK_RPC)"]
    fn real_curve_stable_3pool() {
        let Some(mut sim) = fork_sim() else { return };
        // 3pool coins: DAI 0, USDC 1, USDT 2.
        let mut c = step(VenueKind::CurveStable, CURVE_3POOL, USDC, DAI);
        c.curve_i = 1;
        c.curve_j = 0;
        let steps = [v3(V3_USDC_WETH_500, WETH, USDC), c, v3(V3_DAI_WETH_3000, DAI, WETH)];
        settles(&mut sim, "V3->Curve3pool->V3", FlashSource::MorphoBlue, &steps);
    }

    #[test]
    #[ignore = "needs an archive node (MEV_FORK_RPC)"]
    fn real_balancer_vault_swap() {
        let Some(mut sim) = fork_sim() else { return };
        // Weighted pool, both directions (Morpho funds the loan: the Balancer vault is non-reentrant).
        let mut a = step(VenueKind::BalancerV2, Address::ZERO, WETH, BAL);
        a.pool_id = BAL_BAL_WETH;
        let mut b = step(VenueKind::BalancerV2, Address::ZERO, BAL, WETH);
        b.pool_id = BAL_BAL_WETH;
        settles(&mut sim, "Balancer WETH->BAL->WETH", FlashSource::MorphoBlue, &[a, b]);
        // A Balancer flashloan whose route swaps on a Balancer pool reverts (vault reentrancy lock).
        let mut rt = route(FlashSource::BalancerV2, e18(1), 0, &[a, b]);
        rt.min_profit = e18(1_000);
        let r = sim.run(&rt);
        assert!(!r.status);
        assert_ne!(selector(&r), InsufficientProfit::SELECTOR);
    }

    #[test]
    #[ignore = "needs an archive node (MEV_FORK_RPC)"]
    fn real_uniswap_v4_native_eth() {
        let Some(mut sim) = fork_sim() else { return };
        let mut p = step(VenueKind::UniV4, UNI_V4_POOL_MANAGER, WETH, USDC);
        p.zero_for_one = true;
        p.fee = 500;
        p.tick_spacing = 10;
        p.flags = FLAG_NATIVE;
        p.pool_id = v4_pool_id(Address::ZERO, USDC, 500, 10, Address::ZERO);
        let steps = [p, v3(V3_USDC_WETH_500, USDC, WETH)];
        settles(&mut sim, "V4(native ETH)->V3", FlashSource::MorphoBlue, &steps);
        // And the reverse direction: V3 -> V4 with the native ETH wrapped on the way out.
        let mut q = p;
        q.zero_for_one = false;
        q.token_in = USDC;
        q.token_out = WETH;
        let steps = [v3(V3_USDC_WETH_500, WETH, USDC), q];
        settles(&mut sim, "V3->V4(native ETH out)", FlashSource::MorphoBlue, &steps);
    }

    #[test]
    #[ignore = "needs an archive node (MEV_FORK_RPC)"]
    fn real_erc4626_sdai_and_curve_native_eth() {
        let Some(mut sim) = fork_sim() else { return };
        let mut dep = step(VenueKind::Erc4626, SDAI, DAI, SDAI);
        dep.zero_for_one = true;
        let mut red = step(VenueKind::Erc4626, SDAI, SDAI, DAI);
        red.zero_for_one = false;
        let steps = [v3(V3_DAI_WETH_3000, WETH, DAI), dep, red, v3(V3_DAI_WETH_3000, DAI, WETH)];
        settles(&mut sim, "V3->sDAI deposit->sDAI redeem->V3", FlashSource::MorphoBlue, &steps);

        // Curve stETH/ETH: native ETH in (flags bit2) and native ETH out.
        let mut a = step(VenueKind::CurveStable, CURVE_STETH, WETH, STETH);
        a.flags = FLAG_NATIVE;
        a.curve_i = 0;
        a.curve_j = 1;
        let mut b = step(VenueKind::CurveStable, CURVE_STETH, STETH, WETH);
        b.flags = FLAG_NATIVE;
        b.curve_i = 1;
        b.curve_j = 0;
        settles(&mut sim, "Curve stETH native in/out", FlashSource::MorphoBlue, &[a, b]);
    }

    #[test]
    #[ignore = "needs an archive node (MEV_FORK_RPC)"]
    fn real_curve_tricrypto2() {
        let Some(mut sim) = fork_sim() else { return };
        // tricrypto2 coins: USDT 0, WBTC 1, WETH 2 (uint256 indices).
        let mut t = step(VenueKind::CurveCrypto, CURVE_TRICRYPTO2, WETH, USDT);
        t.curve_i = 2;
        t.curve_j = 0;
        let steps = [t, v3(V3_USDT_WETH_500, USDT, WETH)];
        settles(&mut sim, "tricrypto2->V3 (USDT no-return transfer)", FlashSource::MorphoBlue, &steps);
    }

    // ---- Maker LitePSM and Ring V2 ----

    const QUOTER_V2: Address = address!("0x61fFE014bA17989E743c5F6cB21bF9697530B21e");
    const WBTC: Address = address!("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
    const V3_WBTC_WETH_500: Address = address!("0x4585FE77225b41b697C938B018E2Ac67Ac5a20c0");
    /// Ring V2 WBTC/WETH pair: token0 is fwWBTC (8 decimals), token1 is fwWETH.
    const RING_WBTC_WETH: Address = address!("0x00B06862dE00a7e67a2d6d3FbEEa592A32460de0");
    /// LitePSM storage layout: slot 3 is `tin`, slot 4 is `tout`.
    const PSM_TIN_SLOT: u64 = 3;
    const PSM_TOUT_SLOT: u64 = 4;

    mod quoter {
        alloy_sol_types::sol! {
            struct QuoteParams { address tokenIn; address tokenOut; uint256 amountIn; uint24 fee; uint160 sqrtPriceLimitX96; }
            function quoteExactInputSingle(QuoteParams params) returns (uint256 amountOut, uint160 sqrtPriceX96After, uint32 ticksCrossed, uint256 gasEstimate);
        }
    }

    mod psm_abi {
        alloy_sol_types::sol! {
            function tin() returns (uint256);
            function tout() returns (uint256);
            function to18ConversionFactor() returns (uint256);
            function getReserves() returns (uint112 r0, uint112 r1, uint32 ts);
        }
    }

    /// What a V3 swap returns, from the mainnet QuoterV2 (an eth_call on the fork).
    fn quote_v3(sim: &mut Sim, token_in: Address, token_out: Address, fee: u32, amount_in: U256) -> U256 {
        use alloy_primitives::aliases::{U24, U160};
        let params = quoter::QuoteParams { tokenIn: token_in, tokenOut: token_out, amountIn: amount_in, fee: U24::from(fee), sqrtPriceLimitX96: U160::ZERO };
        let out = sim.view(QUOTER_V2, quoter::quoteExactInputSingleCall { params }.abi_encode());
        U256::from_be_slice(&out[..32])
    }

    fn word(out: &Bytes, i: usize) -> U256 {
        U256::from_be_slice(&out[32 * i..32 * (i + 1)])
    }

    fn psm_state(sim: &mut Sim) -> crate::types::LitePsmState {
        use crate::limits::addrs::LITE_PSM_USDC_A;
        let u128_of = |v: U256| u128::try_from(v).expect("fits u128");
        // HALTED is type(uint256).max: the engine saturates it to u128::MAX.
        let u128_sat = |v: U256| u128::try_from(v).unwrap_or(u128::MAX);
        let tin = u128_sat(word(&sim.view(LITE_PSM_USDC_A, psm_abi::tinCall {}.abi_encode()), 0));
        let tout = u128_sat(word(&sim.view(LITE_PSM_USDC_A, psm_abi::toutCall {}.abi_encode()), 0));
        let to18 = word(&sim.view(LITE_PSM_USDC_A, psm_abi::to18ConversionFactorCall {}.abi_encode()), 0);
        let pocket = PSM_POCKET;
        let gem_balance = u128_of(sim.bal(USDC, pocket));
        let dai_balance = u128_of(sim.bal(DAI, LITE_PSM_USDC_A));
        crate::types::LitePsmState { tin, tout, gem_balance, dai_balance, to18: u64::try_from(to18).expect("to18"), pocket }
    }

    const PSM_POCKET: Address = address!("0x37305B1cD40574E4C5Ce33f8e8306Be057fD7341");

    /// WETH -> USDC -> (sellGem) DAI -> WETH and WETH -> DAI -> (buyGem) USDC -> WETH against the real
    /// LitePSM: the executor's output equals the engine's psm::quote chain exactly, for the given fees.
    fn psm_round(tin: u64, tout: u64) {
        use crate::limits::addrs::LITE_PSM_USDC_A as PSM;
        let overrides = [(PSM, U256::from(PSM_TIN_SLOT), U256::from(tin)), (PSM, U256::from(PSM_TOUT_SLOT), U256::from(tout))];
        let Some(mut sim) = fork_sim_with(&overrides) else { return };
        let st = psm_state(&mut sim);
        assert_eq!((st.tin, st.tout), (u128::from(tin), u128::from(tout)), "storage override took effect");
        assert!(st.dai_balance > 1_000_000_000_000_000_000_000_000 && st.gem_balance > 1_000_000_000_000_000, "PSM is funded: {st:?}");

        // sellGem (USDC -> DAI).
        let usdc = quote_v3(&mut sim, WETH, USDC, 500, e18(1));
        let dai = crate::venues::psm::quote(&st, true, usdc);
        assert!(!dai.is_zero());
        let expected = quote_v3(&mut sim, DAI, WETH, 3000, dai);
        let mut sell = step(VenueKind::LitePsm, PSM, USDC, DAI);
        sell.zero_for_one = true;
        let got = final_amount(&mut sim, "V3->LitePSM sellGem->V3", FlashSource::MorphoBlue, &[v3(V3_USDC_WETH_500, WETH, USDC), sell, v3(V3_DAI_WETH_3000, DAI, WETH)]);
        assert_eq!(got, expected, "sellGem (tin {tin}) must match psm::quote exactly");

        // buyGem (DAI -> USDC).
        let dai = quote_v3(&mut sim, WETH, DAI, 3000, e18(1));
        let usdc = crate::venues::psm::quote(&st, false, dai);
        assert!(!usdc.is_zero());
        let expected = quote_v3(&mut sim, USDC, WETH, 500, usdc);
        let mut buy = step(VenueKind::LitePsm, PSM, DAI, USDC);
        buy.zero_for_one = false;
        let got = final_amount(&mut sim, "V3->LitePSM buyGem->V3", FlashSource::MorphoBlue, &[v3(V3_DAI_WETH_3000, WETH, DAI), buy, v3(V3_USDC_WETH_500, USDC, WETH)]);
        assert_eq!(got, expected, "buyGem (tout {tout}) must match psm::quote exactly");
    }

    #[test]
    #[ignore = "needs an archive node (MEV_FORK_RPC)"]
    fn real_litepsm_zero_fee_matches_quote() {
        psm_round(0, 0);
    }

    #[test]
    #[ignore = "needs an archive node (MEV_FORK_RPC)"]
    fn real_litepsm_with_fees_matches_quote_rounding() {
        // 0.1% in, 0.25% out, then odd values that exercise the floor rounding of fee and gem amount.
        psm_round(1_000_000_000_000_000, 2_500_000_000_000_000);
        psm_round(123_456_789_012_345, 7_654_321_098_765_432);
    }

    #[test]
    #[ignore = "needs an archive node (MEV_FORK_RPC)"]
    fn real_litepsm_halted_direction_reverts() {
        use crate::limits::addrs::LITE_PSM_USDC_A as PSM;
        // HALTED is type(uint256).max: sellGem (tin) reverts, and the engine quotes the direction as dead.
        let overrides = [(PSM, U256::from(PSM_TIN_SLOT), U256::MAX)];
        let Some(mut sim) = fork_sim_with(&overrides) else { return };
        let st = psm_state(&mut sim);
        assert!(!st.can_sell_gem() && st.can_buy_gem());
        let mut sell = step(VenueKind::LitePsm, PSM, USDC, DAI);
        sell.zero_for_one = true;
        let mut rt = route(FlashSource::MorphoBlue, e18(1), 0, &[v3(V3_USDC_WETH_500, WETH, USDC), sell, v3(V3_DAI_WETH_3000, DAI, WETH)]);
        rt.min_profit = e18(1_000);
        let r = sim.run(&rt);
        assert!(!r.status);
        assert_ne!(selector(&r), InsufficientProfit::SELECTOR, "the halted PSM must revert the leg, not settle");
    }

    fn ring_state(sim: &mut Sim) -> crate::types::UniV2State {
        let out = sim.view(RING_WBTC_WETH, psm_abi::getReservesCall {}.abi_encode());
        crate::types::UniV2State {
            reserve0: u128::try_from(word(&out, 0)).expect("r0"),
            reserve1: u128::try_from(word(&out, 1)).expect("r1"),
            fee_ppm: 3000,
        }
    }

    /// Ring pair over fwUSDT/fwWETH: the fwUSDT the pair holds is mostly unbacked, so the swap can only pay out
    /// what the fwUSDT contract holds in USDT. The engine's backing cap matches the chain at the exact boundary.
    #[test]
    #[ignore = "needs an archive node (MEV_FORK_RPC)"]
    fn real_ring_v2_output_is_capped_by_fw_token_backing() {
        use alloy_primitives::keccak256;
        let pair = address!("0x147d15e009a63ebed5196ea029679329204f98fd");
        let fw_usdt = address!("0xef87f4608e601E8564800265AeE1c1FfaDF73283");
        // USDT keeps balances in the mapping at slot 2.
        let slot = keccak256([[0u8; 12].as_slice(), fw_usdt.as_slice(), U256::from(2).to_be_bytes::<32>().as_slice()].concat());
        let read = |overrides: &[(Address, U256, U256)]| {
            let mut sim = fork_sim_with(overrides)?;
            let out = sim.view(pair, psm_abi::getReservesCall {}.abi_encode());
            let v2 = crate::types::UniV2State { reserve0: u128::try_from(word(&out, 0)).expect("r0"), reserve1: u128::try_from(word(&out, 1)).expect("r1"), fee_ppm: 3000 };
            Some((sim, v2))
        };
        let Some((_, v2)) = read(&[]) else { return };
        // fwWETH is token0 of this pair (0xa250 < 0xef87), so WETH -> USDT is zeroForOne.
        let want = crate::venues::univ2::quote(&v2, true, e18(1));
        assert!(!want.is_zero());
        let ring = |from: Address, to: Address| SwapStep { fee: 3000, zero_for_one: from == WETH, ..step(VenueKind::RingV2, pair, from, to) };
        let steps = [ring(WETH, USDT), ring(USDT, WETH)];

        // Backing == the output: executes and matches the V2 round trip; one wei less: the unwrap reverts.
        let mut ok_sim = read(&[(USDT, U256::from_be_bytes(slot.0), want)]).expect("fork").0;
        let got = final_amount(&mut ok_sim, "Ring with exactly enough backing", FlashSource::MorphoBlue, &steps);
        let mut moved = v2;
        crate::venues::univ2::apply(&mut moved, true, e18(1), want);
        assert_eq!(got, crate::venues::univ2::quote(&moved, false, want));

        let mut short_sim = read(&[(USDT, U256::from_be_bytes(slot.0), want - U256::from(1))]).expect("fork").0;
        let mut rt = route(FlashSource::MorphoBlue, e18(1), 0, &steps);
        rt.min_profit = e18(1_000);
        let r = short_sim.run(&rt);
        assert!(!r.status);
        assert_ne!(selector(&r), InsufficientProfit::SELECTOR, "an unwrap above the backing must revert");

        // The engine's quote agrees on both sides of the boundary.
        let state = |b: U256| crate::types::RingV2State { v2, backing0: u128::MAX, backing1: b.to::<u128>(), ..Default::default() };
        assert_eq!(crate::venues::ring::quote(&state(want), true, e18(1)), want);
        assert!(crate::venues::ring::quote(&state(want - U256::from(1)), true, e18(1)).is_zero());
    }

    /// Ring V2 pair (Uniswap V2 over Few Wrapped Tokens, entry tokens are the underlyings): WETH -> WBTC through
    /// Ring then back through Uniswap V3, and the reverse. Exact against the engine's V2 math and the V3 quoter.
    #[test]
    #[ignore = "needs an archive node (MEV_FORK_RPC)"]
    fn real_ring_v2_wrap_swap_unwrap_matches_quote() {
        let Some(mut sim) = fork_sim() else { return };
        let st = ring_state(&mut sim);
        assert!(st.reserve0 > 100_000_000 && st.reserve1 > 1_000_000_000_000_000_000, "pair is funded: {st:?}");
        // The pair's token0 is fwWBTC, so WBTC -> WETH is zeroForOne.
        let ring = |from: Address, to: Address| SwapStep { fee: 3000, zero_for_one: from == WBTC, ..step(VenueKind::RingV2, RING_WBTC_WETH, from, to) };

        // Ring WETH -> WBTC, then V3 WBTC -> WETH.
        let wbtc = crate::venues::univ2::quote(&st, false, e18(1));
        assert!(!wbtc.is_zero());
        let expected = quote_v3(&mut sim, WBTC, WETH, 500, wbtc);
        let got = final_amount(&mut sim, "Ring WETH->WBTC->V3", FlashSource::MorphoBlue, &[ring(WETH, WBTC), v3(V3_WBTC_WETH_500, WBTC, WETH)]);
        assert_eq!(got, expected, "Ring WETH->WBTC must match the V2 quote exactly");

        // V3 WETH -> WBTC, then Ring WBTC -> WETH.
        let wbtc = quote_v3(&mut sim, WETH, WBTC, 500, e18(1));
        let expected = crate::venues::univ2::quote(&st, true, wbtc);
        assert!(!expected.is_zero());
        let got = final_amount(&mut sim, "V3->Ring WBTC->WETH", FlashSource::MorphoBlue, &[v3(V3_WBTC_WETH_500, WETH, WBTC), ring(WBTC, WETH)]);
        assert_eq!(got, expected, "Ring WBTC->WETH must match the V2 quote exactly");

        // Round trip on the pair itself: both legs wrap/swap/unwrap, with the pair state moved by the first.
        let mut moved = st;
        let wbtc = crate::venues::univ2::quote(&moved, false, e18(1));
        crate::venues::univ2::apply(&mut moved, false, e18(1), wbtc);
        let expected = crate::venues::univ2::quote(&moved, true, wbtc);
        let got = final_amount(&mut sim, "Ring round trip", FlashSource::MorphoBlue, &[ring(WETH, WBTC), ring(WBTC, WETH)]);
        assert_eq!(got, expected, "Ring round trip must match the V2 quote chain exactly");
    }
}
