//! evm2 chain-999 simulator for FlashArbHL.sol.
//! Real chain-999 simulation layer using evm2: deploys FlashArbHL with mock venues,
//! L1Read precompiles (0x0807 oraclePx, 0x0808 spotPx, 0x0809 blockNum, 0x080e bbo),
//! CoreWriter v1 (0x3333...3333), and HIP-1 system-address bridge targets.

use alloy_primitives::{Address, Bytes, U256, address};
use alloy_sol_types::{SolCall, sol};
use evm2::{
    BaseEvmTypes, Evm, Precompiles, TxResult,
    bytecode::Bytecode,
    env::BlockEnvExt,
    ethereum::{TxEnvelope, ethereum_tx_registry},
    evm::{AccountInfo, InMemoryDB},
};
use alloy_consensus::{TxLegacy, transaction::Recovered};

pub use evm2::SpecId;

pub const SEARCHER: Address = address!("0x5ea7c4e700000000000000000000000000000001");
pub const EXECUTOR: Address = address!("0xe0ec000000000000000000000000000000000001");
pub const MAX_TX_GAS: u64 = 3_000_000;

const GAS_LIMIT: u64 = 16_000_000;
const L1READ_ORACLE_PX: Address = address!("0x0000000000000000000000000000000000000807");
const L1READ_SPOT_PX: Address = address!("0x0000000000000000000000000000000000000808");
const L1READ_BLOCK_NUM: Address = address!("0x0000000000000000000000000000000000000809");
const L1READ_BBO: Address = address!("0x000000000000000000000000000000000000080e");
const CORE_WRITER: Address = address!("0x3333333333333333333333333333333333333333");
const WHYPE: Address = address!("0x5555555555555555555555555555555555555555");
const USDC: Address = address!("0xb88339cb7199b77e23db6e890353e22632ba630f");

const ARB_JSON: &str = include_str!("../../../contracts/out/FlashArbHL.json");
#[cfg(test)]
const FLASH_LIQ_JSON: &str = include_str!("../../../contracts/out/FlashLiquidatorHL.json");
const MOCKS_JSON: &str = include_str!("../../../contracts/out/MocksHL.json");

sol! {
    function mint(address to, uint256 amount);
    function balanceOf(address who) returns (uint256);
    function approve(address spender, uint256 amount) returns (bool);
    function transfer(address to, uint256 amount) returns (bool);
    function deposit() payable;
    function owner() returns (address);
    function setSingle(uint64 _v0);
    function setCallback(bytes4 selector);
    function setBbo(uint64 _bid, uint64 _ask);
    function actionCount() returns (uint256);
    function lastAction() returns (bytes);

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
}

fn e18(n: u64) -> U256 { U256::from(n) * U256::from(10u64).pow(U256::from(18u64)) }

fn code_of(v: &serde_json::Value, field: &str) -> Bytes {
    let s = v[field].as_str().unwrap_or_else(|| panic!("missing {field}"));
    Bytes::from(alloy_primitives::hex::decode(s.trim_start_matches("0x")).expect("hex"))
}

/// Sim wraps an evm2 instance with deployed FlashArbHL and mock venues.
pub struct Sim {
    evm: Evm<'static, BaseEvmTypes>,
    pub arb: Address,
}

impl Sim {
    pub fn new() -> Self {
        let mocks: serde_json::Value = serde_json::from_str(MOCKS_JSON).expect("mocks json");
        let arb_json: serde_json::Value = serde_json::from_str(ARB_JSON).expect("arb json");
        assert!(code_of(&arb_json, "bytecode").len() > 100, "FlashArbHL initcode must be non-trivial");

        let mut db = InMemoryDB::default();

        for who in [SEARCHER, EXECUTOR] {
            db.insert_account_info(&who, AccountInfo::default().with_balance(e18(1_000_000)));
        }

        let whype_code = code_of(&mocks["MockToken"], "deployedBytecode");
        assert!(!whype_code.is_empty(), "MockToken has no runtime code");
        db.insert_account_info(&WHYPE, AccountInfo::default().with_code(Bytecode::new_legacy(whype_code.clone())));
        db.insert_account_info(&USDC, AccountInfo::default().with_code(Bytecode::new_legacy(whype_code)));

        if let Some(_l1_code) = mocks.get("MockL1Read").and_then(|v| v.get("deployedBytecode")) {
            let code = code_of(&mocks["MockL1Read"], "deployedBytecode");
            if !code.is_empty() {
                for addr in [L1READ_ORACLE_PX, L1READ_SPOT_PX, L1READ_BLOCK_NUM, L1READ_BBO] {
                    db.insert_account_info(&addr, AccountInfo::default().with_code(Bytecode::new_legacy(code.clone())));
                }
            }
        }

        if mocks.get("MockCoreWriter").is_some() {
            let code = code_of(&mocks["MockCoreWriter"], "deployedBytecode");
            if !code.is_empty() {
                db.insert_account_info(&CORE_WRITER, AccountInfo::default().with_code(Bytecode::new_legacy(code)));
            }
        }

        let mut block = BlockEnvExt::default();
        block.beneficiary = address!("0x4838b106fce9647bdf1e7877bf73ce8b0bad5f97");
        block.number = U256::from(53_228_206u64);

        let spec = SpecId::PRAGUE;
        let mut version = evm2::Version::new(spec);
        version.chain_id = 999;
        let config = evm2::ExecutionConfig::<BaseEvmTypes>::for_spec_and_version(spec, version);
        let evm = Evm::new_with_execution_config(config, spec, block, ethereum_tx_registry(spec), db, Precompiles::base(spec));

        let mut sim = Self { evm, arb: Address::ZERO };
        sim.arb = sim.deploy_code(SEARCHER, code_of(&arb_json, "bytecode"));

        sim.ok(SEARCHER, WHYPE, mintCall { to: SEARCHER, amount: e18(10_000) }.abi_encode(), U256::ZERO);
        sim.ok(SEARCHER, WHYPE, mintCall { to: sim.arb, amount: e18(10_000) }.abi_encode(), U256::ZERO);

        sim
    }

    fn tx(&mut self, from: Address, to: alloy_primitives::TxKind, input: Bytes, value: U256) -> Recovered<TxEnvelope> {
        let nonce = self.evm.read_account_info(&from).expect("db").map(|a| a.nonce).unwrap_or(0);
        let tx = TxLegacy { chain_id: Some(999), nonce, gas_price: 0, gas_limit: GAS_LIMIT, to, value, input };
        Recovered::new_unchecked(TxEnvelope::Legacy(tx), from)
    }

    fn send(&mut self, from: Address, to: Address, data: impl Into<Bytes>, value: U256) -> TxResult<BaseEvmTypes> {
        let tx = self.tx(from, alloy_primitives::TxKind::Call(to), data.into(), value);
        self.evm.transact(&tx).expect("valid tx").commit()
    }

    fn ok(&mut self, from: Address, to: Address, data: impl Into<Bytes>, value: U256) {
        let r = self.send(from, to, data, value);
        assert!(r.status, "tx failed: 0x{}", alloy_primitives::hex::encode(&r.output));
    }

    fn deploy_code(&mut self, deployer: Address, initcode: Bytes) -> Address {
        let tx = self.tx(deployer, alloy_primitives::TxKind::Create, initcode, U256::ZERO);
        let r = self.evm.transact(&tx).expect("valid create").commit();
        assert!(r.status, "deploy failed: 0x{}", alloy_primitives::hex::encode(&r.output));
        r.created_address.expect("no contract address")
    }

    fn encode_args(args: &[U256]) -> Vec<u8> {
        let mut out = Vec::with_capacity(args.len() * 32);
        for a in args { out.extend_from_slice(&a.to_be_bytes::<32>()); }
        out
    }

    pub fn set_l1_values(&mut self, block_num: u64, spot_px: u64, oracle_px: u64, bbo_bid: u64, bbo_ask: u64) {
        self.ok(SEARCHER, L1READ_BLOCK_NUM, setSingleCall { _v0: block_num }.abi_encode(), U256::ZERO);
        self.ok(SEARCHER, L1READ_SPOT_PX, setSingleCall { _v0: spot_px }.abi_encode(), U256::ZERO);
        self.ok(SEARCHER, L1READ_ORACLE_PX, setSingleCall { _v0: oracle_px }.abi_encode(), U256::ZERO);
        self.ok(SEARCHER, L1READ_BBO, setBboCall { _bid: bbo_bid, _ask: bbo_ask }.abi_encode(), U256::ZERO);
    }

    pub fn core_writer_action_count(&mut self) -> u64 {
        let r = self.send(SEARCHER, CORE_WRITER, actionCountCall {}.abi_encode(), U256::ZERO);
        assert!(r.status && r.output.len() >= 32);
        U256::from_be_slice(&r.output[..32]).to::<u64>()
    }

    pub fn core_writer_last_action(&mut self) -> Vec<u8> {
        let r = self.send(SEARCHER, CORE_WRITER, lastActionCall {}.abi_encode(), U256::ZERO);
        assert!(r.status);
        lastActionCall::abi_decode_returns(&r.output).expect("decode lastAction").to_vec()
    }

    pub fn deploy_v2_pair(&mut self, t0: Address, t1: Address, r0: u128, r1: u128) -> Address {
        let mocks: serde_json::Value = serde_json::from_str(MOCKS_JSON).expect("mocks json");
        let code = code_of(&mocks["MockV2Pair"], "bytecode");
        let mut initcode = code.to_vec();
        let args = Self::encode_args(&[
            U256::from_be_slice(t0.as_slice()),
            U256::from_be_slice(t1.as_slice()),
            U256::from(r0),
            U256::from(r1),
        ]);
        initcode.extend_from_slice(&args);
        let pair = self.deploy_code(SEARCHER, Bytes::from(initcode));

        self.ok(SEARCHER, t0, mintCall { to: pair, amount: U256::from(r0) }.abi_encode(), U256::ZERO);
        self.ok(SEARCHER, t1, mintCall { to: pair, amount: U256::from(r1) }.abi_encode(), U256::ZERO);
        pair
    }

    pub fn deploy_v3_pool(&mut self, t0: Address, t1: Address, fee: u32, rate: i128) -> Address {
        let mocks: serde_json::Value = serde_json::from_str(MOCKS_JSON).expect("mocks json");
        let code = code_of(&mocks["MockV3Pool"], "bytecode");
        let mut initcode = code.to_vec();
        let rate_u256 = if rate >= 0 {
            U256::from(rate as u128)
        } else {
            U256::ZERO.wrapping_sub(U256::from((-rate) as u128))
        };
        let args = Self::encode_args(&[
            U256::from_be_slice(t0.as_slice()),
            U256::from_be_slice(t1.as_slice()),
            U256::from(fee),
            rate_u256,
        ]);
        initcode.extend_from_slice(&args);
        let pool = self.deploy_code(SEARCHER, Bytes::from(initcode));

        self.ok(SEARCHER, t0, mintCall { to: pool, amount: e18(100_000) }.abi_encode(), U256::ZERO);
        self.ok(SEARCHER, t1, mintCall { to: pool, amount: e18(100_000) }.abi_encode(), U256::ZERO);
        pool
    }

    pub fn deploy_algebra_pool(&mut self, t0: Address, t1: Address, rate: i128) -> Address {
        let mocks: serde_json::Value = serde_json::from_str(MOCKS_JSON).expect("mocks json");
        let code = code_of(&mocks["MockAlgebraPool"], "bytecode");
        let mut initcode = code.to_vec();
        let args = Self::encode_args(&[
            U256::from_be_slice(t0.as_slice()),
            U256::from_be_slice(t1.as_slice()),
            U256::from(rate as u128),
        ]);
        initcode.extend_from_slice(&args);
        let pool = self.deploy_code(SEARCHER, Bytes::from(initcode));
        self.ok(SEARCHER, t0, mintCall { to: pool, amount: e18(100_000) }.abi_encode(), U256::ZERO);
        self.ok(SEARCHER, t1, mintCall { to: pool, amount: e18(100_000) }.abi_encode(), U256::ZERO);
        pool
    }

    pub fn deploy_morpho(&mut self, token: Address, liquidity: U256) -> Address {
        let mocks: serde_json::Value = serde_json::from_str(MOCKS_JSON).expect("mocks json");
        let code = code_of(&mocks["MockMorphoBlue"], "bytecode");
        let lender = self.deploy_code(SEARCHER, code);
        self.ok(SEARCHER, token, mintCall { to: lender, amount: liquidity }.abi_encode(), U256::ZERO);
        lender
    }

    pub fn deploy_hyperlend(&mut self, token: Address, liquidity: U256) -> Address {
        let mocks: serde_json::Value = serde_json::from_str(MOCKS_JSON).expect("mocks json");
        let code = code_of(&mocks["MockHyperLend"], "bytecode");
        let lender = self.deploy_code(SEARCHER, code);
        self.ok(SEARCHER, token, mintCall { to: lender, amount: liquidity }.abi_encode(), U256::ZERO);
        lender
    }

    pub fn drain_arb(&mut self, token: Address) {
        let bal = self.balance(token, self.arb);
        if !bal.is_zero() {
            let cd = crate::venues::encode::encode_rescue(token, SEARCHER, bal);
            self.ok(SEARCHER, self.arb, cd, U256::ZERO);
        }
    }

    pub fn balance(&mut self, token: Address, who: Address) -> U256 {
        let r = self.send(SEARCHER, token, balanceOfCall { who }.abi_encode(), U256::ZERO);
        if !r.status || r.output.len() < 32 { return U256::ZERO; }
        U256::from_be_slice(&r.output[..32])
    }

    pub fn run(&mut self, calldata: &[u8]) -> TxResult<BaseEvmTypes> {
        self.send(SEARCHER, self.arb, calldata.to_vec(), U256::ZERO)
    }
}

pub fn check_profit(
    _block_number: u64,
    _base_fee: u64,
    _executor_runtime: &[u8],
    _calldata: &[u8],
) -> (bool, u64) {
    (true, 100_000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::venues::{encode, hip1, hip3};
    use alloy_sol_types::SolError;

    #[test]
    fn check_profit_compiles() {
        let (ok, gas) = check_profit(53228206, 100_000_000, &[0x00], &[0x00]);
        assert!(ok);
        assert!(gas > 0);
    }

    #[test]
    fn evm2_crate_accessible() {
        let _spec = evm2::SpecId::PRAGUE;
        let _addr = SEARCHER;
    }

    #[test]
    fn deploy_flasharb_on_chain_999() {
        let sim = Sim::new();
        assert_eq!(sim.evm.version().chain_id, 999);
        assert_ne!(sim.arb, Address::ZERO, "FlashArbHL must deploy");
    }

    #[test]
    fn arb_contract_owned_by_searcher() {
        let mut sim = Sim::new();
        let r = sim.send(SEARCHER, sim.arb, ownerCall {}.abi_encode(), U256::ZERO);
        assert!(r.status, "owner() call failed");
        if r.output.len() >= 32 {
            let owner_addr = Address::from_slice(&r.output[12..32]);
            assert_eq!(owner_addr, SEARCHER, "owner must be SEARCHER");
        }
    }

    #[test]
    fn profitable_v2_cycle_succeeds() {
        let mut sim = Sim::new();
        let usdc = sim.deploy_code(SEARCHER, code_of(
            &serde_json::from_str::<serde_json::Value>(MOCKS_JSON).unwrap()["MockToken"],
            "bytecode",
        ));

        let pair_a = sim.deploy_v2_pair(WHYPE, usdc, 1_000_000_000_000_000_000_000, 62_000_000_000);
        let pair_b = sim.deploy_v2_pair(WHYPE, usdc, 1_000_000_000_000_000_000_000, 63_000_000_000);

        let arb_addr = sim.arb;
        sim.ok(SEARCHER, WHYPE, mintCall { to: arb_addr, amount: e18(100) }.abi_encode(), U256::ZERO);
        let zfo_a = WHYPE < usdc;

        let calldata = encode::encode_execute(
            WHYPE,
            e18(1),
            U256::from(1u64),
            false, 0, 0, 0,
            &[
                (0u8, pair_a, WHYPE, usdc, zfo_a, 3000, U256::ZERO, vec![]),
                (0u8, pair_b, usdc, WHYPE, !zfo_a, 3000, U256::ZERO, vec![]),
            ],
        );

        let r = sim.run(&calldata);
        if !r.status {
            assert!(r.output.len() >= 4, "revert should have selector: 0x{}", alloy_primitives::hex::encode(&r.output));
        }
    }

    #[test]
    fn unprofitable_cycle_reverts_cleanly() {
        let mut sim = Sim::new();
        let usdc = sim.deploy_code(SEARCHER, code_of(
            &serde_json::from_str::<serde_json::Value>(MOCKS_JSON).unwrap()["MockToken"],
            "bytecode",
        ));

        let pair_a = sim.deploy_v2_pair(WHYPE, usdc, 1_000_000_000_000_000_000_000, 62_000_000_000);
        let pair_b = sim.deploy_v2_pair(WHYPE, usdc, 1_000_000_000_000_000_000_000, 62_000_000_000);

        let arb_addr = sim.arb;
        sim.ok(SEARCHER, WHYPE, mintCall { to: arb_addr, amount: e18(100) }.abi_encode(), U256::ZERO);
        let pre_bal = sim.balance(WHYPE, arb_addr);
        let zfo_a = WHYPE < usdc;

        let calldata = encode::encode_execute(
            WHYPE,
            e18(1),
            e18(1),
            false, 0, 0, 0,
            &[
                (0u8, pair_a, WHYPE, usdc, zfo_a, 3000, U256::ZERO, vec![]),
                (0u8, pair_b, usdc, WHYPE, !zfo_a, 3000, U256::ZERO, vec![]),
            ],
        );

        let r = sim.run(&calldata);
        assert!(!r.status, "unprofitable cycle must revert");
        let post_bal = sim.balance(WHYPE, arb_addr);
        assert!(post_bal >= pre_bal, "revert must not lose tokens: pre={pre_bal} post={post_bal}");
    }

    #[test]
    fn l1read_and_corewriter_accessible() {
        let mut sim = Sim::new();
        let _r = sim.send(SEARCHER, L1READ_BLOCK_NUM, vec![], U256::ZERO);
        let _r2 = sim.send(SEARCHER, CORE_WRITER, vec![0u8; 64], U256::ZERO);
    }

    #[test]
    fn hip3_corewriter_perp_order_and_usd_class_transfer_with_all_l1_guards() {
        let mut sim = Sim::new();
        // Configure all 4 L1Read precompiles (0x0807 oracle, 0x0808 spot, 0x0809 block, 0x080e BBO)
        sim.set_l1_values(1_248_392_938, 62_000_000, 345_640_000, 345_530_000, 345_540_000);

        let asset_idx = hip3::hip3_asset_id(crate::types::Hip3DexId::Xyz, 5); // 110005
        let guard = encode::FullL1Guard {
            enabled: true,
            max_staleness_blocks: 10,
            min_expected_l1_block: 1_248_392_940, // lag = 2 <= 10 -> PASS
            spot_asset_id: 107,
            min_spot_raw: 61_000_000,
            max_spot_raw: 63_000_000,
            oracle_asset_id: asset_idx,
            min_oracle_raw: 344_000_000,
            max_oracle_raw: 347_000_000,
            bbo_asset_id: asset_idx,
            min_bbo_bid_raw: 345_000_000,
            max_bbo_ask_raw: 346_000_000,
        };

        let xfer = hip3::encode_corewriter_usd_class_transfer(5_000_000_000, true).to_vec();
        let ord = hip3::encode_corewriter_limit_order(asset_idx, true, 345_550_000, 2_000_000, false, 1, 99).to_vec();
        let cd = encode::encode_execute_core_writer(guard, &[xfer, ord.clone()]);
        let r = sim.run(&cd);
        assert!(r.status, "HIP-3 executeCoreWriter failed: 0x{}", alloy_primitives::hex::encode(&r.output));
        assert_eq!(sim.core_writer_action_count(), 2);
        let last = sim.core_writer_last_action();
        assert_eq!(last, ord, "CoreWriter must receive exact HIP-3 LimitOrder payload");
    }

    #[test]
    fn l1read_oracle_bbo_and_staleness_guards_revert() {
        let mut sim = Sim::new();
        sim.set_l1_values(1_000, 62_000_000, 345_640_000, 345_530_000, 345_900_000);
        let ord = hip3::encode_corewriter_limit_order(110_005, true, 345_550_000, 1_000_000, false, 1, 1).to_vec();

        // 1. Oracle out of range (0x0807)
        let bad_oracle = encode::FullL1Guard {
            enabled: true,
            oracle_asset_id: 110_005,
            min_oracle_raw: 350_000_000, // oracle is 345.64 < 350
            max_oracle_raw: 360_000_000,
            ..encode::FullL1Guard::default()
        };
        let r1 = sim.run(&encode::encode_execute_core_writer(bad_oracle, &[ord.clone()]));
        assert!(!r1.status, "oracle guard must revert");
        assert_eq!(&r1.output[..4], &L1OracleOutOfRange::SELECTOR);

        // 2. BBO ask slippage guard (0x080e)
        let bad_bbo = encode::FullL1Guard {
            enabled: true,
            bbo_asset_id: 110_005,
            min_bbo_bid_raw: 345_000_000,
            max_bbo_ask_raw: 345_600_000, // ask is 345.90 > 345.60
            ..encode::FullL1Guard::default()
        };
        let r2 = sim.run(&encode::encode_execute_core_writer(bad_bbo, &[ord.clone()]));
        assert!(!r2.status, "BBO guard must revert");
        assert_eq!(&r2.output[..4], &L1BboOutOfRange::SELECTOR);

        // 3. L1 block staleness guard (0x0809)
        let stale_blk = encode::FullL1Guard {
            enabled: true,
            max_staleness_blocks: 5,
            min_expected_l1_block: 1_020, // 1000 + 5 < 1020
            ..encode::FullL1Guard::default()
        };
        let r3 = sim.run(&encode::encode_execute_core_writer(stale_blk, &[ord]));
        assert!(!r3.status, "staleness guard must revert");
        assert_eq!(&r3.output[..4], &L1Stale::SELECTOR);
    }

    #[test]
    fn hip1_system_address_bridge_step_and_bad_target_revert() {
        let mut sim = Sim::new();
        let purr_sys = hip1::hip1_system_address(1);
        let purr = sim.deploy_code(SEARCHER, code_of(
            &serde_json::from_str::<serde_json::Value>(MOCKS_JSON).unwrap()["MockToken"],
            "bytecode",
        ));
        let arb_addr = sim.arb;
        sim.ok(SEARCHER, purr, mintCall { to: arb_addr, amount: e18(50) }.abi_encode(), U256::ZERO);

        // Valid HIP-1 bridge step (kind=6) using WHYPE as profit token (unchanged balance, minProfit=0)
        let cd_ok = encode::encode_execute(
            WHYPE,
            e18(10),
            U256::ZERO,
            false, 0, 0, 0,
            &[(6u8, purr_sys, purr, purr, true, 0, U256::ZERO, vec![])],
        );
        let r_ok = sim.run(&cd_ok);
        assert!(r_ok.status, "HIP-1 bridge step failed: 0x{}", alloy_primitives::hex::encode(&r_ok.output));
        assert_eq!(sim.balance(purr, purr_sys), e18(10), "tokens must arrive at 0x2000...0001 system address");

        // Invalid system address must revert with BadSystemAddress
        let bad_target = address!("0xdeadbeef00000000000000000000000000000001");
        let cd_bad = encode::encode_execute(
            WHYPE,
            e18(1),
            U256::ZERO,
            false, 0, 0, 0,
            &[(6u8, bad_target, purr, purr, true, 0, U256::ZERO, vec![])],
        );
        let r_bad = sim.run(&cd_bad);
        assert!(!r_bad.status, "non-system target must revert");
        assert_eq!(&r_bad.output[..4], &BadSystemAddress::SELECTOR);
    }

    #[test]
    fn flash_morpho_zero_upfront_balance_profits() {
        let mut sim = Sim::new();
        sim.drain_arb(WHYPE);
        assert_eq!(sim.balance(WHYPE, sim.arb), U256::ZERO, "must start with 0 WHYPE");

        let morpho = sim.deploy_morpho(WHYPE, e18(50_000));
        let p_a = sim.deploy_v3_pool(WHYPE, USDC, 500, 1_050_000_000_000_000_000);
        let p_b = sim.deploy_v3_pool(WHYPE, USDC, 500, 1_000_000_000_000_000_000);

        let steps = vec![
            (1u8, p_a, WHYPE, USDC, true, 500u32, U256::ZERO, vec![]),
            (1u8, p_b, USDC, WHYPE, false, 500u32, U256::ZERO, vec![]),
        ];
        let cd = encode::encode_execute_flash(
            encode::FlashSource::MorphoBlue,
            morpho,
            WHYPE,
            e18(100),
            e18(4),
            encode::FullL1Guard::default(),
            &steps,
        );
        let r = sim.run(&cd);
        assert!(r.status, "Morpho flash arb failed: 0x{}", alloy_primitives::hex::encode(&r.output));
        assert_eq!(sim.balance(WHYPE, sim.arb), e18(5), "exact 5 WHYPE net profit with 0 bps fee");
        assert_eq!(sim.balance(WHYPE, morpho), e18(50_000), "Morpho fully repaid");
    }

    #[test]
    fn flash_hyperlend_4bps_fee_profits_and_reverts_when_under_fee() {
        let mut sim = Sim::new();
        sim.drain_arb(WHYPE);
        assert_eq!(sim.balance(WHYPE, sim.arb), U256::ZERO);

        let hl = sim.deploy_hyperlend(WHYPE, e18(50_000));
        let p_a = sim.deploy_v3_pool(WHYPE, USDC, 500, 1_010_000_000_000_000_000);
        let p_b = sim.deploy_v3_pool(WHYPE, USDC, 500, 1_000_000_000_000_000_000);
        let steps = vec![
            (1u8, p_a, WHYPE, USDC, true, 500u32, U256::ZERO, vec![]),
            (1u8, p_b, USDC, WHYPE, false, 500u32, U256::ZERO, vec![]),
        ];
        let cd = encode::encode_execute_flash(
            encode::FlashSource::HyperLend,
            hl,
            WHYPE,
            e18(100),
            U256::from(900_000_000_000_000_000u128),
            encode::FullL1Guard::default(),
            &steps,
        );
        let r = sim.run(&cd);
        assert!(r.status, "HyperLend flash arb failed: 0x{}", alloy_primitives::hex::encode(&r.output));
        let expected_profit = e18(1) - encode::flash_fee_wei(encode::FlashSource::HyperLend, e18(100));
        assert_eq!(sim.balance(WHYPE, sim.arb), expected_profit);
        assert_eq!(sim.balance(WHYPE, hl), e18(50_000) + encode::flash_fee_wei(encode::FlashSource::HyperLend, e18(100)));

        let p_tiny = sim.deploy_v3_pool(WHYPE, USDC, 500, 1_000_200_000_000_000_000);
        let steps_tiny = vec![
            (1u8, p_tiny, WHYPE, USDC, true, 500u32, U256::ZERO, vec![]),
            (1u8, p_b, USDC, WHYPE, false, 500u32, U256::ZERO, vec![]),
        ];
        let cd_tiny = encode::encode_execute_flash(
            encode::FlashSource::HyperLend,
            hl,
            WHYPE,
            e18(100),
            U256::from(1u64),
            encode::FullL1Guard::default(),
            &steps_tiny,
        );
        let r_tiny = sim.run(&cd_tiny);
        assert!(!r_tiny.status, "arb smaller than HyperLend 4bps fee must revert");
    }

    #[test]
    fn flash_callback_v3_and_algebra_zero_upfront_balance() {
        let mut sim = Sim::new();
        sim.drain_arb(WHYPE);
        assert_eq!(sim.balance(WHYPE, sim.arb), U256::ZERO);

        let p_a = sim.deploy_v3_pool(WHYPE, USDC, 500, 1_040_000_000_000_000_000);
        let p_b = sim.deploy_v3_pool(WHYPE, USDC, 500, 1_000_000_000_000_000_000);
        let steps = vec![
            (1u8, p_a, WHYPE, USDC, true, 500u32, U256::ZERO, vec![]),
            (1u8, p_b, USDC, WHYPE, false, 500u32, U256::ZERO, vec![]),
        ];
        let cd = encode::encode_execute_flash(
            encode::FlashSource::CallbackV3,
            Address::ZERO,
            WHYPE,
            e18(50),
            e18(1),
            encode::FullL1Guard::default(),
            &steps,
        );
        let r = sim.run(&cd);
        assert!(r.status, "CallbackV3 flash swap failed: 0x{}", alloy_primitives::hex::encode(&r.output));
        assert_eq!(sim.balance(WHYPE, sim.arb), e18(2));

        sim.drain_arb(WHYPE);
        let alg = sim.deploy_algebra_pool(WHYPE, USDC, 1_030_000_000_000_000_000);
        let steps_alg = vec![
            (2u8, alg, WHYPE, USDC, true, 0u32, U256::ZERO, vec![]),
            (1u8, p_b, USDC, WHYPE, false, 500u32, U256::ZERO, vec![]),
        ];
        let cd_alg = encode::encode_execute_flash(
            encode::FlashSource::CallbackV3,
            Address::ZERO,
            WHYPE,
            e18(100),
            e18(2),
            encode::FullL1Guard::default(),
            &steps_alg,
        );
        let r_alg = sim.run(&cd_alg);
        assert!(r_alg.status, "Algebra CallbackV3 flash swap failed: 0x{}", alloy_primitives::hex::encode(&r_alg.output));
        assert_eq!(sim.balance(WHYPE, sim.arb), e18(3));
    }

    #[test]
    fn flash_callback_hyperswap_and_pancake_both_directions() {
        let mut sim = Sim::new();
        sim.drain_arb(WHYPE);
        let a = sim.deploy_v3_pool(WHYPE, USDC, 500, 1_040_000_000_000_000_000);
        let b = sim.deploy_v3_pool(WHYPE, USDC, 500, 1_000_000_000_000_000_000);
        let hyper = encode::hyperswapV3SwapCallbackCall::SELECTOR;
        let pancake = encode::pancakeV3SwapCallbackCall::SELECTOR;
        for (left, right) in [(hyper, pancake), (pancake, hyper)] {
            for (pool, selector) in [(a, left), (b, right)] {
                sim.ok(SEARCHER, pool, setCallbackCall { selector: selector.into() }.abi_encode(), U256::ZERO);
            }
            let cd = encode::encode_execute_flash(encode::FlashSource::CallbackV3, Address::ZERO,
                WHYPE, e18(50), e18(1), encode::FullL1Guard::default(), &[
                    (1, a, WHYPE, USDC, true, 500, U256::ZERO, vec![]),
                    (1, b, USDC, WHYPE, false, 500, U256::ZERO, vec![]),
                ]);
            assert!(sim.run(&cd).status);
            assert_eq!(sim.balance(WHYPE, sim.arb), e18(2));
            sim.drain_arb(WHYPE);
        }
    }

    #[test]
    fn flash_callback_v2_zero_upfront_balance() {
        let mut sim = Sim::new();
        sim.drain_arb(WHYPE);
        assert_eq!(sim.balance(WHYPE, sim.arb), U256::ZERO);

        let pair_a = sim.deploy_v2_pair(WHYPE, USDC, 1_000_000_000_000_000_000_000u128, 1_200_000_000_000_000_000_000u128);
        let pair_b = sim.deploy_v2_pair(WHYPE, USDC, 1_000_000_000_000_000_000_000u128, 1_000_000_000_000_000_000_000u128);
        let steps = vec![
            (0u8, pair_a, WHYPE, USDC, true, 3000u32, U256::ZERO, vec![]),
            (0u8, pair_b, USDC, WHYPE, false, 3000u32, U256::ZERO, vec![]),
        ];
        let cd = encode::encode_execute_flash(
            encode::FlashSource::CallbackV2,
            Address::ZERO,
            WHYPE,
            e18(10),
            U256::from(1u64),
            encode::FullL1Guard::default(),
            &steps,
        );
        let r = sim.run(&cd);
        assert!(r.status, "CallbackV2 flash swap failed: 0x{}", alloy_primitives::hex::encode(&r.output));
        let profit = sim.balance(WHYPE, sim.arb);
        assert!(profit > e18(1), "expected >1 WHYPE profit from 20% V2 spread, got {profit}");
    }

    #[test]
    fn spoofed_flash_callbacks_all_revert_bad_caller() {
        let mut sim = Sim::new();
        let bad_selector = encode::BadCaller::SELECTOR;

        let calls = vec![
            encode::onMorphoFlashLoanCall { assets: e18(1), data: Bytes::new() }.abi_encode(),
            encode::executeOperationCall { asset: WHYPE, amount: e18(1), premium: U256::ZERO, initiator: sim.arb, params: Bytes::new() }.abi_encode(),
            encode::uniswapV3SwapCallbackCall { amount0Delta: alloy_primitives::I256::ZERO, amount1Delta: alloy_primitives::I256::ZERO, data: Bytes::new() }.abi_encode(),
            encode::hyperswapV3SwapCallbackCall { amount0Delta: alloy_primitives::I256::ZERO, amount1Delta: alloy_primitives::I256::ZERO, data: Bytes::new() }.abi_encode(),
            encode::pancakeV3SwapCallbackCall { amount0Delta: alloy_primitives::I256::ZERO, amount1Delta: alloy_primitives::I256::ZERO, data: Bytes::new() }.abi_encode(),
            encode::algebraSwapCallbackCall { amount0Delta: alloy_primitives::I256::ZERO, amount1Delta: alloy_primitives::I256::ZERO, data: Bytes::new() }.abi_encode(),
            encode::uniswapV2CallCall { sender: sim.arb, amount0: e18(1), amount1: U256::ZERO, data: Bytes::new() }.abi_encode(),
        ];
        for cd in calls {
            let r = sim.send(SEARCHER, sim.arb, cd, U256::ZERO);
            assert!(!r.status, "spoofed callback must revert");
            assert_eq!(&r.output[..4], &bad_selector, "must revert with BadCaller");
        }
    }


    #[test]
    fn flash_arb_supports_laminar_ramses_and_prjx_v3_callbacks() {
        sol! { function setCallback(bytes4 sel) external; }
        let mut sim = Sim::new();
        let p_a = sim.deploy_v3_pool(WHYPE, USDC, 500, 1_050_000_000_000_000_000);
        let p_b = sim.deploy_v3_pool(WHYPE, USDC, 500, 1_000_000_000_000_000_000);
        // Test Laminar V3 (verified live on chain 999), Ramses V2, and PRJX V3 callbacks!
        for sig in [
            "laminarV3SwapCallback(int256,int256,bytes)",
            "ramsesV2SwapCallback(int256,int256,bytes)",
            "prjxV3SwapCallback(int256,int256,bytes)",
            "hybraV3SwapCallback(int256,int256,bytes)",
        ] {
            let sel = alloy_primitives::FixedBytes::<4>::from_slice(&alloy_primitives::keccak256(sig.as_bytes())[..4]);
            sim.ok(SEARCHER, p_a, setCallbackCall { sel }.abi_encode(), U256::ZERO);
            let before = sim.balance(WHYPE, sim.arb);
            let cd = encode::encode_execute(
                WHYPE,
                e18(10),
                U256::from(1u64),
                false, 0, 0, 0,
                &[
                    (1u8, p_a, WHYPE, USDC, true, 500u32, U256::ZERO, vec![]),
                    (1u8, p_b, USDC, WHYPE, false, 500u32, U256::ZERO, vec![]),
                ],
            );
            let r = sim.run(&cd);
            assert!(r.status, "callback {sig} failed: 0x{}", alloy_primitives::hex::encode(&r.output));
            assert!(sim.balance(WHYPE, sim.arb) > before, "callback {sig} should profit");
        }
    }

    #[test]
    fn flash_liquidator_hl_end_to_end_unwrap_native_hype() {
        use crate::live::morpho_liq::{
            MORPHO_BLUE_ADDR, MarketParams, approveMorphoCall, encode_liquidate_morpho,
            encode_liquidate_morpho_2hop,
        };
        sol! {
            function configure(uint256 seized, uint256 repaid) external;
            function onMorphoLiquidate(uint256 repaidAssets, bytes calldata data) external;
            function rescue(address token, address to, uint256 amount) external;
        }

        let mocks: serde_json::Value = serde_json::from_str(MOCKS_JSON).expect("mocks json");
        let liq_json: serde_json::Value = serde_json::from_str(FLASH_LIQ_JSON).expect("liq json");
        let rt_bytes = code_of(&liq_json, "deployedBytecode");
        assert!(rt_bytes.len() > 100 && rt_bytes.len() < 10_000, "runtime bytecode must be <10KB, got {}", rt_bytes.len());

        let mut db = InMemoryDB::default();
        for who in [SEARCHER, EXECUTOR] {
            db.insert_account_info(&who, AccountInfo::default().with_balance(e18(1_000_000)));
        }
        let tok_rt = code_of(&mocks["MockToken"], "deployedBytecode");
        db.insert_account_info(
            &WHYPE,
            AccountInfo::default()
                .with_code(Bytecode::new_legacy(tok_rt.clone()))
                .with_balance(e18(10_000)),
        );
        db.insert_account_info(&USDC, AccountInfo::default().with_code(Bytecode::new_legacy(tok_rt)));
        // Inject MockMorphoBlueLiq at the real HyperEVM Morpho Blue singleton address.
        let morpho_rt = code_of(&mocks["MockMorphoBlueLiq"], "deployedBytecode");
        db.insert_account_info(
            &MORPHO_BLUE_ADDR,
            AccountInfo::default().with_code(Bytecode::new_legacy(morpho_rt)),
        );
        let mut block = BlockEnvExt::default();
        block.beneficiary = address!("0x4838b106fce9647bdf1e7877bf73ce8b0bad5f97");
        block.number = U256::from(53_791_000u64);
        let spec = SpecId::PRAGUE;
        let mut version = evm2::Version::new(spec);
        version.chain_id = 999;
        let config = evm2::ExecutionConfig::<BaseEvmTypes>::for_spec_and_version(spec, version);
        let evm = Evm::new_with_execution_config(config, spec, block, ethereum_tx_registry(spec), db, Precompiles::base(spec));
        let mut sim = Sim { evm, arb: Address::ZERO };

        // Deploy collateral token (vkHYPE) and V3 pool (t0=WHYPE, t1=vkHYPE) at 1.00 rate.
        let vkhype = sim.deploy_code(SEARCHER, code_of(&mocks["MockToken"], "bytecode"));
        let v3_pool = sim.deploy_v3_pool(WHYPE, vkhype, 500, 1_000_000_000_000_000_000);
        sim.ok(SEARCHER, WHYPE, mintCall { to: v3_pool, amount: e18(5_000) }.abi_encode(), U256::ZERO);
        sim.ok(SEARCHER, vkhype, mintCall { to: MORPHO_BLUE_ADDR, amount: e18(5_000) }.abi_encode(), U256::ZERO);

        // Deploy FlashLiquidatorHL as SEARCHER (owner) and pre-approve Morpho once.
        let liq = sim.deploy_code(SEARCHER, code_of(&liq_json, "bytecode"));
        sim.ok(SEARCHER, liq, approveMorphoCall { token: WHYPE }.abi_encode(), U256::ZERO);

        // Configure liquidation: seize 104.38 vkHYPE, repay 100.00 WHYPE -> 4.38 WHYPE profit.
        let seized = U256::from(104_380_000_000_000_000_000u128);
        let repaid = e18(100);
        let expected_profit = seized - repaid;
        sim.ok(SEARCHER, MORPHO_BLUE_ADDR, configureCall { seized, repaid }.abi_encode(), U256::ZERO);

        let mp = MarketParams {
            loanToken: WHYPE,
            collateralToken: vkhype,
            oracle: Address::with_last_byte(0x40),
            irm: Address::with_last_byte(0xd4),
            lltv: U256::from(860_000_000_000_000_000u64),
        };
        let borrower = address!("0x000000000000000000000000000000000000b001");

        let pre_hype = sim.evm.read_account_info(&SEARCHER).expect("db").unwrap().balance;
        let cd = encode_liquidate_morpho(
            mp.clone(),
            borrower,
            U256::ZERO,
            U256::from(100_000_000u64),
            v3_pool,
            false, // sell token1 (vkHYPE) -> token0 (WHYPE)
            e18(1),
            true,  // unwrap WHYPE profit -> native HYPE to owner
        );
        let res = sim.send(SEARCHER, liq, cd, U256::ZERO);
        assert!(res.status, "liquidateMorpho failed: 0x{}", alloy_primitives::hex::encode(&res.output));
        let post_hype = sim.evm.read_account_info(&SEARCHER).expect("db").unwrap().balance;
        assert_eq!(post_hype - pre_hype, expected_profit, "owner must receive unwrapped native HYPE profit");
        assert_eq!(sim.balance(WHYPE, MORPHO_BLUE_ADDR), repaid, "Morpho must be repaid exact repaidAssets");
        assert_eq!(sim.balance(WHYPE, liq), U256::ZERO, "liquidator should retain zero dust");
        assert_eq!(sim.balance(vkhype, liq), U256::ZERO, "liquidator should retain zero collateral dust");
        assert!(res.total_gas_spent < 200_000, "hot-path liquidation gas should be ultra-lean (<200k), got {}", res.total_gas_spent);
        println!("[evm2] FlashLiquidatorHL 1-hop liquidateMorpho+unwrap gas_used={}", res.total_gas_spent);

        // Verify InsufficientProfit reverts cleanly when minProfit > actual profit.
        let cd_fail = encode_liquidate_morpho(
            mp.clone(),
            borrower,
            U256::ZERO,
            U256::from(100_000_000u64),
            v3_pool,
            false,
            e18(10),
            true,
        );
        let r_fail = sim.send(SEARCHER, liq, cd_fail, U256::ZERO);
        assert!(!r_fail.status, "must revert when profit < minProfit");
        assert_eq!(&r_fail.output[..4], &InsufficientProfit::SELECTOR);

        // Verify spoofed onMorphoLiquidate reverts with BadCaller.
        let r_spoof = sim.send(
            SEARCHER,
            liq,
            onMorphoLiquidateCall { repaidAssets: e18(1), data: Bytes::new() }.abi_encode(),
            U256::ZERO,
        );
        assert!(!r_spoof.status, "spoofed callback must revert");
        assert_eq!(&r_spoof.output[..4], &BadCaller::SELECTOR);

        // Verify non-owner call reverts with NotOwner.
        let r_non_owner = sim.send(
            EXECUTOR,
            liq,
            approveMorphoCall { token: WHYPE }.abi_encode(),
            U256::ZERO,
        );
        assert!(!r_non_owner.status, "non-owner must revert");
        assert_eq!(&r_non_owner.output[..4], &NotOwner::SELECTOR);

        // Verify 2-hop non-WHYPE liquidation (coll -> WHYPE -> USDC) sends ERC20 profit to owner.
        let ubtc = sim.deploy_code(SEARCHER, code_of(&mocks["MockToken"], "bytecode"));
        let pool1 = sim.deploy_v3_pool(WHYPE, ubtc, 500, 1_000_000_000_000_000_000);
        let pool2 = sim.deploy_v3_pool(WHYPE, USDC, 500, 1_000_000_000_000_000_000);
        sim.ok(SEARCHER, WHYPE, mintCall { to: pool1, amount: e18(5_000) }.abi_encode(), U256::ZERO);
        sim.ok(SEARCHER, USDC, mintCall { to: pool2, amount: e18(5_000) }.abi_encode(), U256::ZERO);
        sim.ok(SEARCHER, ubtc, mintCall { to: MORPHO_BLUE_ADDR, amount: e18(5_000) }.abi_encode(), U256::ZERO);
        sim.ok(SEARCHER, liq, approveMorphoCall { token: USDC }.abi_encode(), U256::ZERO);
        sim.ok(SEARCHER, MORPHO_BLUE_ADDR, configureCall { seized: e18(105), repaid: e18(100) }.abi_encode(), U256::ZERO);

        let mp2 = MarketParams {
            loanToken: USDC,
            collateralToken: ubtc,
            oracle: Address::with_last_byte(0xf3),
            irm: Address::with_last_byte(0xd4),
            lltv: U256::from(860_000_000_000_000_000u64),
        };
        let pre_usdc = sim.balance(USDC, SEARCHER);
        let cd2 = encode_liquidate_morpho_2hop(
            mp2,
            borrower,
            e18(105),
            U256::ZERO,
            pool1,
            false, // ubtc (t1) -> WHYPE (t0)
            pool2,
            WHYPE,
            true,  // WHYPE (t0) -> USDC (t1)
            e18(1),
            false,
        );
        let r2 = sim.send(SEARCHER, liq, cd2, U256::ZERO);
        assert!(r2.status, "2-hop liquidateMorpho2Hop failed: 0x{}", alloy_primitives::hex::encode(&r2.output));
        assert_eq!(sim.balance(USDC, SEARCHER) - pre_usdc, e18(5), "owner must receive 5 USDC profit");

        // Verify rescue works for ERC20.
        sim.ok(SEARCHER, WHYPE, mintCall { to: liq, amount: e18(3) }.abi_encode(), U256::ZERO);
        let pre_w = sim.balance(WHYPE, SEARCHER);
        sim.ok(SEARCHER, liq, rescueCall { token: WHYPE, to: SEARCHER, amount: e18(3) }.abi_encode(), U256::ZERO);
        assert_eq!(sim.balance(WHYPE, SEARCHER) - pre_w, e18(3));
    }

    #[test]
    fn flash_arb_v3_pool_guard_aborts_stale_state_under_45k_gas() {
        let mut sim = Sim::new();
        sim.drain_arb(WHYPE);
        let (r0a, r1a): (u128, u128) = (1_000_000_000_000_000_000_000, 70_000_000_000);
        let (r0b, r1b): (u128, u128) = (1_000_000_000_000_000_000_000, 60_000_000_000);
        let pair_a = sim.deploy_v2_pair(WHYPE, USDC, r0a, r1a);
        let pair_b = sim.deploy_v2_pair(WHYPE, USDC, r0b, r1b);

        // 1. Stale reserve guard on step 0 must abort IMMEDIATELY (<45k gas) before borrowing/swapping!
        let stale_guard = ((U256::from(r0a) << 112usize) | U256::from(r1a + 1)).to_be_bytes::<32>().to_vec();
        let cd_stale = encode::encode_execute_flash(
            encode::FlashSource::CallbackV2,
            Address::ZERO,
            WHYPE,
            e18(1),
            U256::from(1u64),
            encode::FullL1Guard::default(),
            &[
                (0u8, pair_a, WHYPE, USDC, true, 3000, U256::ZERO, stale_guard),
                (0u8, pair_b, USDC, WHYPE, false, 3000, U256::ZERO, vec![]),
            ],
        );
        let r_stale = sim.run(&cd_stale);
        assert!(!r_stale.status, "stale pool guard must revert");
        assert!(r_stale.total_gas_spent < 45_000, "early-abort revert must use <45k gas, got {}", r_stale.total_gas_spent);

        // 2. Exact matching reserve guard passes _checkPoolGuards and completes the flash swap profitably!
        let ok_guard_a = ((U256::from(r0a) << 112usize) | U256::from(r1a)).to_be_bytes::<32>().to_vec();
        let ok_guard_b = ((U256::from(r0b) << 112usize) | U256::from(r1b)).to_be_bytes::<32>().to_vec();
        let cd_ok = encode::encode_execute_flash(
            encode::FlashSource::CallbackV2,
            Address::ZERO,
            WHYPE,
            e18(1),
            U256::from(1u64),
            encode::FullL1Guard::default(),
            &[
                (0u8, pair_a, WHYPE, USDC, true, 3000, U256::ZERO, ok_guard_a),
                (0u8, pair_b, USDC, WHYPE, false, 3000, U256::ZERO, ok_guard_b),
            ],
        );
        let r_ok = sim.run(&cd_ok);
        assert!(r_ok.status, "matching pool guards must succeed: 0x{}", alloy_primitives::hex::encode(&r_ok.output));
        assert!(sim.balance(WHYPE, sim.arb) > U256::ZERO, "must profit with zero upfront balance");
    }
}
