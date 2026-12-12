use super::*;
use crate::limits::addrs::USDC;
use alloy_consensus::{TxLegacy, transaction::Recovered};
use alloy_primitives::TxKind;
use evm2::{
    BaseEvmTypes, Evm, ExecutionConfig, Precompiles, SpecId, TxResult, Version,
    bytecode::Bytecode,
    env::BlockEnvExt,
    ethereum::{TxEnvelope, ethereum_tx_registry},
    evm::{AccountInfo, InMemoryDB},
};

const COLL: Address = address!("0000000000000000000000000000000000009999");
const SALE: Address = address!("000000000000000000000000000000000000a001");
const PAY: Address = address!("000000000000000000000000000000000000a002");
const ACCOUNT: Address = address!("000000000000000000000000000000000000a003");
const QUOTER: Address = address!("000000000000000000000000000000000000a004");
const ONE: u128 = 1_000_000_000_000_000_000;

sol! {
    function mint(address to, uint256 amount);
    function onMorphoFlashLoan(uint256 amount,bytes data);
    function uniswapV3SwapCallback(int256 amount0,int256 amount1,bytes data);
}

struct Fixture(Evm<'static, BaseEvmTypes>);
impl Fixture {
    fn new() -> Self {
        Self::with_market(false)
    }
    fn with_market(native: bool) -> Self {
        let mocks: Value = serde_json::from_str(include_str!("../../../contracts/out/MocksHL.json")).unwrap();
        let mut db = InMemoryDB::default();
        for (to, kind) in [
            (WHYPE, "MockToken"),
            (USDC, "MockToken"),
            (COLL, "MockToken"),
            (MORPHO, if native { "MockBlueLiquidation" } else { "MockMorphoBlue" }),
            (MARKET, "MockLoanMarket"),
            (SALE, "MockDebtPool"),
            (PAY, "MockDebtPool"),
            (PROBE, "probe"),
            (QUOTER, "curve"),
        ] {
            let code = match kind {
                "probe" => {
                    if native {
                        BLUE_HEX.trim()
                    } else {
                        PROBE_HEX.trim()
                    }
                }
                "curve" => CURVE_HEX.trim(),
                _ => mocks[kind]["deployedBytecode"].as_str().unwrap(),
            };
            let mut a = AccountInfo::default().with_code(Bytecode::new_legacy(hex::decode(code).unwrap().into()));
            if to == WHYPE {
                a = a.with_balance(U256::from(10 * ONE));
            }
            db.insert_account_info(&to, a);
        }
        let spec = SpecId::PRAGUE;
        let mut version = Version::new(spec);
        version.chain_id = 999;
        let config = ExecutionConfig::<BaseEvmTypes>::for_spec_and_version(spec, version);
        let mut s = Self(Evm::new_with_execution_config(config, spec, BlockEnvExt::default(), ethereum_tx_registry(spec), db, Precompiles::base(spec)));
        for (token, to, n) in [
            (USDC, MORPHO, 200_000_000),
            (WHYPE, MORPHO, 3 * ONE),
            (WHYPE, ACCOUNT, ONE),
            (USDC, ACCOUNT, 100_000_000),
            (USDC, PAY, 500_000_000),
            (WHYPE, MARKET, 2 * ONE),
            (COLL, MARKET, 2 * ONE),
            (WHYPE, SALE, 2 * ONE),
        ] {
            let result = s.execute(ACCOUNT, token, mintCall { to, amount: U256::from(n) }.abi_encode(), true);
            assert!(result.status);
        }
        s
    }
    fn execute(&mut self, from: Address, to: Address, input: Vec<u8>, commit: bool) -> TxResult<BaseEvmTypes> {
        let nonce = self.0.read_account_info(&from).unwrap().map(|a| a.nonce).unwrap_or(0);
        let t = TxLegacy { chain_id: Some(999), nonce, gas_price: 0, gas_limit: GAS_LIMIT, to: TxKind::Call(to), value: U256::ZERO, input: input.into() };
        let tx = Recovered::new_unchecked(TxEnvelope::Legacy(t), from);
        let p = self.0.transact(&tx).unwrap();
        if commit { p.commit() } else { p.discard() }
    }
}
fn calldata(collateral: Address, share: u32, bid: u128, floor: u128) -> Vec<u8> {
    let mut plan = Plan { account: ACCOUNT, collateral, debt: USDC, sales: vec![], repayments: vec![] };
    if share != 0 {
        plan.repayments.push(Leg { pool: PAY, share });
        if collateral != WHYPE {
            plan.sales.push(Leg { pool: SALE, share: 1_000_000 });
        }
    }
    probeCall { plan, bid: U256::from(bid), reserve: U256::from(floor) }.abi_encode()
}

#[test]
fn real_loan_callback_closes_and_accounts_for_every_unit() {
    let mut f = Fixture::new();
    for token in [WHYPE, COLL] {
        let p = f.execute(Address::ZERO, PROBE, calldata(token, 0, 0, 0), false);
        assert!(p.status, "{:?}", p.output);
        let preview = unpack(&p.output).unwrap().r;
        assert_eq!(preview.repaid, U256::from(50_000_000));
        assert_eq!(preview.seized, U256::from(11 * ONE / 10));
        let trial = f.execute(Address::ZERO, PROBE, calldata(token, 1_000_000, ONE / 100, ONE / 50), false);
        assert!(trial.status, "{:?}", trial.output);
        let result = unpack(&trial.output).unwrap();
        assert_eq!(result.r.repaid, preview.repaid);
        assert_eq!(result.r.borrowed, U256::from(100_000_000));
        assert_eq!(result.convertedWhype, U256::from(11 * ONE / 10));
        assert_eq!(result.r.spent, U256::from(ONE));
        assert_eq!(result.r.surplus, U256::from(9 * ONE / 100));
        assert!(!f.execute(Address::ZERO, PROBE, calldata(token, 1_000_000, ONE / 100, 9 * ONE / 100), false).status);
        assert!(!f.execute(Address::ZERO, PROBE, calldata(token, 999_999, 0, 1), false).status);
    }
}
#[test]
fn arbitrary_callers_and_callbacks_fail() {
    let mut f = Fixture::new();
    assert!(!f.execute(ACCOUNT, PROBE, calldata(WHYPE, 1_000_000, 0, 0), false).status);
    let cmd = onMorphoFlashLoanCall { amount: U256::ONE, data: Bytes::new() }.abi_encode();
    assert!(!f.execute(ACCOUNT, PROBE, cmd, false).status);
    let cmd = uniswapV3SwapCallbackCall { amount0: alloy_primitives::I256::ONE, amount1: alloy_primitives::I256::MINUS_ONE, data: Bytes::new() }.abi_encode();
    assert!(!f.execute(ACCOUNT, PROBE, cmd, false).status);
}
#[test]
fn quote_alone_does_not_change_state() {
    let mut f = Fixture::new();
    let req = curveCall { pool: PAY, forward: true, exactIn: false, quantities: vec![U256::from(25_000_000), U256::from(50_000_000)] }.abi_encode();
    assert!(!f.execute(ACCOUNT, QUOTER, req.clone(), false).status);
    let measured = f.execute(Address::ZERO, QUOTER, req, true);
    assert!(measured.status);
    let quotes = curveCall::abi_decode_returns(&measured.output).unwrap();
    assert_eq!(quotes[0][0], U256::from(ONE / 2));
    assert_eq!(quotes[1][0], U256::from(ONE));
    assert!(f.execute(Address::ZERO, PROBE, calldata(WHYPE, 1_000_000, 0, 1), false).status);
}

#[test]
fn wrapped_debt_never_counts_unused_loan_as_profit() {
    let mut f = Fixture::new();
    let plan = Plan { account: ACCOUNT, collateral: COLL, debt: WHYPE, sales: vec![Leg { pool: SALE, share: 1_000_000 }], repayments: vec![] };
    let cd = probeCall { plan, bid: U256::from(ONE / 100), reserve: U256::from(ONE / 50) }.abi_encode();
    let trial = f.execute(Address::ZERO, PROBE, cd, false);
    assert!(trial.status, "{:?}", trial.output);
    let r = unpack(&trial.output).unwrap();
    assert_eq!(r.r.borrowed, U256::from(ONE));
    assert_eq!(r.r.repaid, U256::from(ONE / 2));
    assert_eq!(r.convertedWhype, U256::from(55 * ONE / 100));
    assert_eq!(r.r.spent, r.r.repaid);
    assert_eq!(r.r.surplus, U256::from(4 * ONE / 100));
}

#[test]
fn native_morpho_pays_only_the_selected_shares() {
    use alloy_sol_types::SolValue;
    let mut f = Fixture::with_market(true);
    let id = alloy_primitives::keccak256((USDC, WHYPE, MORPHO, Address::ZERO, U256::from(8 * ONE / 10)).abi_encode());
    for n in [1u8, 7, 10, 20] {
        let plan = Plan { account: ACCOUNT, collateral: WHYPE, debt: USDC, sales: vec![], repayments: vec![Leg { pool: PAY, share: 1_000_000 }] };
        let cd = probeBlueCall { plan, id, parts: n, bid: U256::from(ONE / 1000), reserve: U256::from(ONE / 1000) }.abi_encode();
        let trial = f.execute(Address::ZERO, PROBE, cd, false);
        assert!(trial.status, "{:?}", trial.output);
        let r = unpack(&trial.output).unwrap();
        assert!(r.r.borrowed.is_zero());
        assert_eq!(r.r.repaid, U256::from(n as u128 * 5_000_000));
        assert_eq!(r.r.surplus, U256::from(n as u128 * ONE / 100 - ONE / 1000));
    }
}

#[test]
fn round_splits_only_at_cumulative_boundaries() {
    let c = [Curve::default(), Curve::default(), Curve::default()];
    let xs = legs(&c, [1, 1, 1, 0, 0, 0], 3).unwrap();
    assert_eq!(xs.iter().map(|v| v.share).collect::<Vec<_>>(), [333333, 333333, 333334]);
    assert!(legs(&c, [1, 1, 1, 0, 0, 0], 4).is_err());
}
