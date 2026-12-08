//! Instant LOCAL bundle verifier: runs a searcher's candidate transactions on evm2 over the
//! block-accurate state, with NO remote debug_traceCall. The executor is deployed once into a
//! reusable base overlay; each verification clones that overlay, funds nothing new, executes the
//! candidates sequentially as the searcher, and reports the exact receipt status, gas used,
//! coinbase payment and net ETH + WETH profit.

use crate::fork::SharedBackend;
use crate::limits::*;
use alloy_consensus::{TxLegacy, transaction::Recovered};
use alloy_primitives::{Address, Bytes, TxKind, U256, address};
use alloy_sol_types::{SolCall, sol};
use evm2::{
    BaseEvmTypes, Evm, Precompiles, SpecId,
    env::BlockEnv,
    ethereum::ethereum_tx_registry,
    evm::{Cache, CacheDB, DbRef},
};
use std::time::Instant;

sol! {
    function balanceOf(address who) external view returns (uint256);
}

/// The searcher account: holds no code, starts every verification with SEARCHER_BALANCE.
pub const SEARCHER: Address = address!("0x5ea7c4e700000000000000000000000000000001");
pub const SEARCHER_BALANCE: u128 = 1_000 * 10u128.pow(18);
/// Address a runtime-code executor is installed at.
pub const RUNTIME_EXECUTOR: Address = address!("0xe0ec000000000000000000000000000000000001");
/// Upper bounds of one verified transaction (also the cap on estimated gas).
pub const MAX_TX_GAS: u64 = 15_000_000;
const WETH_BALANCE_GAS: u64 = 100_000;
const DEPLOY_GAS: u64 = 15_000_000;

/// How the executor gets into the verifier's base state.
#[derive(Clone, Debug)]
pub enum Executor {
    /// Constructor bytecode, deployed once by the searcher.
    Initcode(Bytes),
    /// Runtime bytecode installed at [RUNTIME_EXECUTOR] (no constructor state).
    Runtime(Bytes),
    /// Already present in the supplied state.
    Deployed(Address),
}

/// One candidate transaction: calldata to the executor and a gas limit (0 = estimate with a dry run).
#[derive(Clone, Debug)]
pub struct CandidateTx {
    pub calldata: Bytes,
    pub gas_limit: u64,
}

/// Why a verification could not complete (distinct from a transaction that reverted).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    TooManyTxs,
    Evm(&'static str),
    WethBalance,
    EstimateReverted,
}

#[derive(Clone, Copy, Debug)]
pub struct VerifyResult {
    /// Every transaction ran and succeeded.
    pub status: bool,
    pub tx_count: usize,
    pub reverted: usize,
    /// Receipt gas (after refunds, with the calldata floor) of each transaction.
    pub tx_gas: [u64; MAX_CALLS_PER_PLAN],
    pub gas_used: u64,
    /// What the block's fee recipient gained: priority fees plus direct transfers.
    pub coinbase_wei: U256,
    /// Change of the searcher's ETH + WETH (gas paid included), in wei.
    pub profit_wei: i128,
    pub elapsed_us: u64,
    pub fault: Option<Fault>,
}

impl VerifyResult {
    fn faulted(fault: Fault, started: Instant) -> Self {
        Self {
            status: false,
            tx_count: 0,
            reverted: 0,
            tx_gas: [0; MAX_CALLS_PER_PLAN],
            gas_used: 0,
            coinbase_wei: U256::ZERO,
            profit_wei: 0,
            elapsed_us: started.elapsed().as_micros() as u64,
            fault: Some(fault),
        }
    }
}

type Overlay = CacheDB<DbRef<SharedBackend>>;

fn overlay(backend: &SharedBackend, cache: Cache) -> Overlay {
    let mut db = CacheDB::new(DbRef::new(backend.clone()));
    db.cache = cache;
    db
}

fn make_evm(spec: SpecId, block: BlockEnv, db: Overlay) -> Evm<'static, BaseEvmTypes> {
    Evm::new(spec, block, ethereum_tx_registry(spec), db, Precompiles::base(spec))
}

fn legacy_tx(caller: Address, nonce: u64, to: TxKind, input: Bytes, gas: u64, gas_price: u128) -> Recovered<evm2::ethereum::TxEnvelope> {
    let tx = TxLegacy { chain_id: Some(1), nonce, gas_price, gas_limit: gas, to, value: U256::ZERO, input };
    Recovered::new_unchecked(evm2::ethereum::TxEnvelope::Legacy(tx), caller)
}

fn balance(evm: &mut Evm<'_, BaseEvmTypes>, who: Address) -> U256 {
    evm.read_account_info(&who).ok().flatten().map(|a| a.balance).unwrap_or_default()
}

fn nonce_of(evm: &mut Evm<'_, BaseEvmTypes>, who: Address) -> u64 {
    evm.read_account_info(&who).ok().flatten().map(|a| a.nonce).unwrap_or(0)
}

/// The caller's ETH + WETH.
fn wealth(evm: &mut Evm<'_, BaseEvmTypes>, caller: Address, weth: Address, gas_price: u128) -> Result<U256, Fault> {
    let eth = balance(evm, caller);
    let nonce = nonce_of(evm, caller);
    let call = balanceOfCall { who: caller }.abi_encode();
    let tx = legacy_tx(caller, nonce, TxKind::Call(weth), call.into(), WETH_BALANCE_GAS, gas_price);
    let r = evm.call_tx(&tx).map_err(|_| Fault::WethBalance)?;
    if !r.status || r.output.len() < 32 {
        return Err(Fault::WethBalance);
    }
    Ok(eth + U256::from_be_slice(&r.output[..32]))
}

/// Reusable base state plus the executor; verifies bundles in well under 2 ms once warm.
pub struct BundleVerifier {
    backend: SharedBackend,
    spec: SpecId,
    block: BlockEnv,
    base: Cache,
    caller: Address,
    executor: Address,
    weth: Address,
    gas_price: u128,
}

impl BundleVerifier {
    /// Builds the base overlay using the default [SEARCHER] caller.
    pub fn new(
        backend: &SharedBackend,
        spec: SpecId,
        block: BlockEnv,
        state: &Cache,
        executor: Executor,
        executor_balance: U256,
        weth: Address,
        gas_price: u128,
    ) -> Result<Self, String> {
        Self::new_with_caller(backend, spec, block, state, executor, executor_balance, weth, gas_price, SEARCHER)
    }

    /// Builds the base overlay from accepted state ("trigger" cache after a replayed transaction),
    /// funds caller (e.g. live searcher EOA for Executor::Deployed) and deploys the executor ONCE.
    pub fn new_with_caller(
        backend: &SharedBackend,
        spec: SpecId,
        block: BlockEnv,
        state: &Cache,
        executor: Executor,
        executor_balance: U256,
        weth: Address,
        gas_price: u128,
        caller: Address,
    ) -> Result<Self, String> {
        assert!(gas_price > 0, "gas_price must be positive");
        let mut base = state.clone();
        let mut searcher = base.accounts.get(&caller).cloned().flatten().unwrap_or_default();
        searcher.balance = U256::from(SEARCHER_BALANCE);
        base.accounts.insert(caller, Some(searcher));
        let basefee: u128 = block.basefee.to();
        let exec_addr = match executor {
            Executor::Deployed(a) => a,
            Executor::Runtime(code) => {
                let info = evm2::AccountInfo::default().with_balance(executor_balance).with_code(evm2::bytecode::Bytecode::from_stored(code));
                base.accounts.insert(RUNTIME_EXECUTOR, Some(info));
                RUNTIME_EXECUTOR
            }
            Executor::Initcode(init) => {
                let mut evm = make_evm(spec, block, overlay(backend, base.clone()));
                let nonce = nonce_of(&mut evm, caller);
                let tx = legacy_tx(caller, nonce, TxKind::Create, init, DEPLOY_GAS, basefee);
                let r = evm.transact(&tx).map_err(|e| format!("deploy executor: {e}"))?.commit();
                let Some(addr) = r.created_address.filter(|_| r.status) else {
                    return Err(format!("deploy executor failed: {:?}", r.stop));
                };
                let delta = evm.overlay_db().cache.clone();
                drop(evm);
                base.merge(delta);
                if !executor_balance.is_zero() {
                    let mut info = base.accounts.get(&addr).cloned().flatten().unwrap_or_default();
                    info.balance = executor_balance;
                    base.accounts.insert(addr, Some(info));
                }
                addr
            }
        };
        // Refund the deploy's gas cost so every verification starts from the same funded caller.
        let mut s = base.accounts.get(&caller).cloned().flatten().unwrap_or_default();
        s.balance = U256::from(SEARCHER_BALANCE);
        base.accounts.insert(caller, Some(s));
        Ok(Self { backend: backend.clone(), spec, block, base, caller, executor: exec_addr, weth, gas_price })
    }

    pub fn executor(&self) -> Address {
        self.executor
    }

    /// Verifies one bundle (up to MAX_CALLS_PER_PLAN transactions, executed in order).
    pub fn verify(&self, txs: &[CandidateTx]) -> VerifyResult {
        let started = Instant::now();
        if txs.is_empty() || txs.len() > MAX_CALLS_PER_PLAN {
            return VerifyResult::faulted(Fault::TooManyTxs, started);
        }
        let mut evm = make_evm(self.spec, self.block, overlay(&self.backend, self.base.clone()));
        let before = match wealth(&mut evm, self.caller, self.weth, self.gas_price) {
            Ok(w) => w,
            Err(f) => return VerifyResult::faulted(f, started),
        };
        let coinbase_before = balance(&mut evm, self.block.beneficiary);
        let mut res = VerifyResult {
            status: true,
            tx_count: 0,
            reverted: 0,
            tx_gas: [0; MAX_CALLS_PER_PLAN],
            gas_used: 0,
            coinbase_wei: U256::ZERO,
            profit_wei: 0,
            elapsed_us: 0,
            fault: None,
        };
        for (i, c) in txs.iter().enumerate() {
            let nonce = nonce_of(&mut evm, self.caller);
            let mut gas = c.gas_limit.min(MAX_TX_GAS);
            if gas == 0 {
                // Dry run on the same state (call_tx commits nothing), capped at MAX_TX_GAS.
                let probe = legacy_tx(self.caller, nonce, TxKind::Call(self.executor), c.calldata.clone(), MAX_TX_GAS, self.gas_price);
                match evm.call_tx(&probe) {
                    Ok(r) if r.status => gas = (r.total_gas_spent * 13 / 10).min(MAX_TX_GAS),
                    Ok(_) => return VerifyResult::faulted(Fault::EstimateReverted, started),
                    Err(_) => return VerifyResult::faulted(Fault::Evm("estimate"), started),
                }
            }
            let tx = legacy_tx(self.caller, nonce, TxKind::Call(self.executor), c.calldata.clone(), gas, self.gas_price);
            let r = match evm.transact(&tx) {
                Ok(e) => e.commit(),
                Err(_) => return VerifyResult::faulted(Fault::Evm("transact"), started),
            };
            res.tx_count += 1;
            res.tx_gas[i] = r.tx_gas_used();
            res.gas_used += r.tx_gas_used();
            if !r.status {
                res.reverted += 1;
                res.status = false;
            }
        }
        let after = match wealth(&mut evm, self.caller, self.weth, self.gas_price) {
            Ok(w) => w,
            Err(f) => return VerifyResult::faulted(f, started),
        };
        res.coinbase_wei = balance(&mut evm, self.block.beneficiary).saturating_sub(coinbase_before);
        res.profit_wei = if after >= before { i128::try_from(after - before).unwrap_or(i128::MAX) } else { -i128::try_from(before - after).unwrap_or(i128::MAX) };
        res.elapsed_us = started.elapsed().as_micros() as u64;
        res
    }

    /// Verifies up to MAX_EVM_VERIFY_CANDIDATES bundles in parallel; out[i] answers bundles[i].
    pub fn verify_many(&self, bundles: &[&[CandidateTx]], out: &mut [Option<VerifyResult>; MAX_EVM_VERIFY_CANDIDATES]) -> usize {
        let n = bundles.len().min(MAX_EVM_VERIFY_CANDIDATES);
        std::thread::scope(|s| {
            let mut handles: [Option<std::thread::ScopedJoinHandle<'_, VerifyResult>>; MAX_EVM_VERIFY_CANDIDATES] = Default::default();
            for i in 0..n {
                let b = bundles[i];
                handles[i] = Some(s.spawn(move || self.verify(b)));
            }
            for i in 0..n {
                out[i] = handles[i].take().and_then(|h| h.join().ok());
            }
        });
        n
    }
}
