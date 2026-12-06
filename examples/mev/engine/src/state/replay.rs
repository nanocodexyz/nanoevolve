//! Block replay on evm2 1.0.0 over the fork backend, with fast prefetch and rolling state.
//!
//! A block is replayed on a fork pinned to its parent, transaction by transaction, under
//! Ethereum's block rules. Before execution the block's whole prestate is fetched in a few batched
//! JSON-RPC calls; after a block that matched its header the accepted state is written into the
//! backend cache and the pin moves to that block, so the next block starts warm (no state is
//! re-fetched). Each transaction's info, logs and the accepted state so far reach a callback, which
//! is where the incremental graph updater and strategy triggers hook in.

use crate::state::discovery::ChainRpc;
use crate::fork::{BlockchainDb, BlockchainDbMeta, ForkEnv, ForkedDatabase, SharedBackend};
use alloy_consensus::{Transaction as _, transaction::Recovered};
use alloy_eips::BlockId;
use alloy_primitives::{Address, B256, Log, U256};
use alloy_provider::Provider;
use alloy_rpc_types_eth::Block;
use evm2::{
    BaseEvmTypes, Evm, Precompiles,
    block::{
        BlockExecutor,
        ethereum::{EthBlockExecutionCtx, EthBlockExecutor, EthBlockRules, EthReceiptBuilder},
    },
    env::BlockEnv,
    ethereum::ethereum_tx_registry,
    evm::Cache,
};
use std::{borrow::Cow, time::Instant};

type Tx = Recovered<alloy_consensus::EthereumTxEnvelope<alloy_consensus::TxEip4844>>;

/// A block with its transactions recovered, ready to replay.
pub struct BlockData {
    pub block: Block,
    pub env: ForkEnv,
    pub txs: Vec<Tx>,
}

impl BlockData {
    pub fn new(block: Block) -> Self {
        let env = ForkEnv::from_header(1, &block.header);
        let txs = block
            .transactions
            .clone()
            .into_transactions()
            .map(|tx| {
                let (envelope, signer) = tx.inner.into_parts();
                Recovered::new_unchecked(envelope.map_eip4844(alloy_consensus::TxEip4844::from), signer)
            })
            .collect();
        Self { block, env, txs }
    }

    pub fn number(&self) -> u64 {
        self.block.header.number
    }

    /// The environment of the next block as a builder would see it: number + 1, 12 s later, the
    /// next base fee, and the given fee recipient.
    pub fn next_env(&self, beneficiary: Address) -> BlockEnv {
        let h = &self.block.header;
        let mut b = self.env.block;
        b.number = U256::from(h.number + 1);
        b.timestamp = U256::from(h.timestamp + 12);
        let next = alloy_eips::eip1559::BaseFeeParams::ethereum().next_block_base_fee(h.gas_used, h.gas_limit, h.base_fee_per_gas.unwrap_or_default());
        b.basefee = U256::from(next);
        b.beneficiary = beneficiary;
        b
    }
}

/// A transaction of the replayed block, after it ran.
#[derive(Clone, Copy, Debug)]
pub struct TxInfo {
    pub index: usize,
    pub hash: B256,
    pub from: Address,
    pub to: Option<Address>,
    pub status: bool,
    /// Receipt gas: max(spent - refund, calldata floor).
    pub gas_used: u64,
    /// What the block's fee recipient gained from this transaction (priority fee plus transfers).
    pub coinbase_wei: U256,
}

/// What a callback decides after a transaction.
pub enum Next {
    Continue,
    Stop,
}

/// The result of replaying a block (or part of it).
#[derive(Clone, Debug, Default)]
pub struct ReplaySummary {
    pub executed: usize,
    pub gas_used: u64,
    /// Whether the whole block ran and its gas matched the header.
    pub matches_header: Option<bool>,
    pub replay_ms: u64,
}

fn balance<T: evm2::config::EvmTypes>(evm: &mut Evm<'_, T>, who: Address) -> U256 {
    evm.read_account_info(&who).ok().flatten().map(|a| a.balance).unwrap_or_default()
}

/// Replays data's block on backend (pinned to the parent block), calling on_tx after each
/// transaction with its info, its logs and the accepted state so far. If the whole block runs, its
/// post-execution changes run as well and the final accepted state is returned.
pub fn replay_block(backend: &SharedBackend, data: &BlockData, mut on_tx: impl FnMut(&TxInfo, &[Log], &Cache) -> Next) -> Result<(ReplaySummary, Option<Cache>), String> {
    let start = Instant::now();
    let env = &data.env;
    let header = &data.block.header;
    let evm = Evm::<'static, BaseEvmTypes>::new(env.spec_id, env.block, ethereum_tx_registry(env.spec_id), ForkedDatabase::new(backend.clone()), Precompiles::base(env.spec_id));
    let ctx = EthBlockExecutionCtx {
        tx_count_hint: Some(data.txs.len()),
        parent_hash: header.parent_hash,
        parent_beacon_block_root: header.parent_beacon_block_root,
        ommers: Cow::Borrowed(&[]),
        withdrawals: data.block.withdrawals.as_ref().map(|w| Cow::Owned(w.to_vec())),
    };
    let rules = EthBlockRules::new(&alloy_hardforks::EthereumChainHardforks::mainnet(), header.number, None);
    let mut executor = EthBlockExecutor::new(evm, ctx, rules, EthReceiptBuilder::default());
    executor.apply_pre_execution_changes().map_err(|e| format!("pre-execution: {e}"))?;
    let coinbase = header.beneficiary;
    let mut summary = ReplaySummary::default();
    for (index, tx) in data.txs.iter().enumerate() {
        let before = balance(&mut executor.evm, coinbase);
        let mut logs: Vec<Log> = Vec::new();
        let mut status = false;
        let out = executor
            .execute_transaction_with_result_closure(tx, |r| {
                logs = r.logs.clone();
                status = r.status;
            })
            .map_err(|e| format!("tx {index}: {e}"))?;
        summary.gas_used += out.tx_gas_used();
        summary.executed += 1;
        let after = balance(&mut executor.evm, coinbase);
        let info = TxInfo { index, hash: *tx.inner().tx_hash(), from: tx.signer(), to: tx.inner().to(), status, gas_used: out.tx_gas_used(), coinbase_wei: after.saturating_sub(before) };
        if let Next::Stop = on_tx(&info, &logs, &executor.evm.overlay_db().cache) {
            summary.replay_ms = start.elapsed().as_millis() as u64;
            return Ok((summary, None));
        }
    }
    let cache = executor.evm.overlay_db().cache.clone();
    let output = executor.finish().map_err(|e| format!("finish: {e}"))?;
    summary.matches_header = Some(output.result.gas_used == header.gas_used);
    summary.replay_ms = start.elapsed().as_millis() as u64;
    Ok((summary, Some(cache)))
}

/// Fetches what replaying the whole block reads before it runs: the block's prestate (one trace
/// plus code for accounts not cached yet), the state the block's system calls and withdrawals
/// touch, and the accounts the trace leaves out (those that do not exist yet). Returns a
/// description for the record.
pub fn prefetch(rpc: &ChainRpc, backend: &SharedBackend, data: &BlockData) -> Result<String, String> {
    use alloy_eips::{eip2935::HISTORY_STORAGE_ADDRESS as history, eip4788::BEACON_ROOTS_ADDRESS as beacon_roots};
    use alloy_eips::{eip7002::WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS as wr, eip7251::CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS as cr};
    let header = &data.block.header;
    let mut accounts = vec![header.beneficiary, beacon_roots, history, wr, cr];
    let mut slots = Vec::new();
    for slot in 0..4u64 {
        slots.push((wr, U256::from(slot)));
        slots.push((cr, U256::from(slot)));
    }
    let ts = U256::from(header.timestamp % 8191);
    slots.push((beacon_roots, ts));
    slots.push((beacon_roots, ts + U256::from(8191)));
    slots.push((history, U256::from((header.number - 1) % 8191)));
    for tx in &data.txs {
        accounts.push(tx.signer());
        if let Some(to) = tx.inner().to() {
            accounts.push(to);
        }
    }
    accounts.sort();
    accounts.dedup();
    if let Some(w) = &data.block.withdrawals {
        accounts.extend(w.iter().map(|w| w.address));
    }
    let (trace, extra) = std::thread::scope(|s| {
        let extra = s.spawn(|| backend.prefetch(accounts, slots.into_iter().map(|(a, k)| (a, k.into()))));
        let trace = backend.prefetch_block(BlockId::number(header.number));
        let extra = extra.join().map_err(|_| "prefetch panicked".to_string())?;
        Ok::<_, String>((trace.map_err(|e| e.to_string())?, extra.map_err(|e| e.to_string())?))
    })?;
    let repaired = repair_codeless_accounts(rpc, backend, header.number - 1)?;
    Ok(format!("trace {trace:?}, extra {extra:?}, repaired {repaired}"))
}

/// Root cause of the block 26568866 divergence (tx 267, receipt gas 193794 vs 73971 replayed).
///
/// The prestate trace is requested with disableCode (code is most of its size) and the tracer
/// leaves out a zero nonce. An account with balance 0, nonce 0 and code, such as the 2016-era
/// token 0x45601d04..., therefore reads back as balance 0 / nonce 0 / no code, and the fork
/// backend's account_from_parts turns that into "account does not exist" and caches it as absent
/// (and the later code fetch skips it because it only fetches code for accounts that exist). The
/// bot calls extcodesize(token) first, saw 0, and reverted after 1,403 gas.
///
/// The durable fix belongs in fork/prestate.rs (trace_prestate): build the first-pass account as
/// Some(AccountInfo{balance, nonce}) whatever its values, so it enters the code fetch, and only
/// then collapse an all-empty account to None. This function applies the same correction here:
/// every account the cache holds as absent is re-read (code first, then balance and nonce for the
/// ones that have code) at the pinned parent block, in two batched JSON-RPC rounds, and the ones
/// that exist are written back. Returns how many were repaired.
pub fn repair_codeless_accounts(rpc: &ChainRpc, backend: &SharedBackend, state_block: u64) -> Result<usize, String> {
    use crate::state::discovery::hex_value;
    use serde_json::json;
    let db = backend.data();
    let absent: Vec<Address> = db.accounts().into_iter().filter(|(_, info)| info.is_none()).map(|(a, _)| a).collect();
    if absent.is_empty() {
        return Ok(0);
    }
    assert!(absent.len() <= MAX_ABSENT_RECHECK, "too many absent accounts to re-read: {}", absent.len());
    let tag = format!("0x{state_block:x}");
    let codes = rpc.batch(absent.iter().map(|a| ("eth_getCode", json!([a, tag]))).collect());
    let with_code: Vec<(Address, alloy_primitives::Bytes)> =
        absent.iter().zip(codes).filter_map(|(a, c)| c.and_then(|v| hex_value(&v)).filter(|c| !c.is_empty()).map(|c| (*a, c.into()))).collect();
    if with_code.is_empty() {
        return Ok(0);
    }
    let mut reqs = Vec::with_capacity(with_code.len() * 2);
    for (a, _) in &with_code {
        reqs.push(("eth_getBalance", json!([a, tag])));
        reqs.push(("eth_getTransactionCount", json!([a, tag])));
    }
    let res = rpc.batch(reqs);
    let num = |v: &Option<serde_json::Value>| v.as_ref().and_then(|v| hex_value(v)).map(|b| U256::from_be_slice(&b)).unwrap_or_default();
    for (i, (a, code)) in with_code.iter().enumerate() {
        let balance = num(&res[2 * i]);
        let nonce = u64::try_from(num(&res[2 * i + 1])).unwrap_or(0);
        let info = evm2::AccountInfo::default().with_balance(balance).with_nonce(nonce).with_code(evm2::bytecode::Bytecode::from_stored(code.clone()));
        db.insert_account(*a, Some(info));
    }
    Ok(with_code.len())
}

/// Upper bound on accounts re-read by [repair_codeless_accounts] (a block touches far fewer).
pub const MAX_ABSENT_RECHECK: usize = 16_384;

/// Moves a backend to the next block: writes the replayed block's final state into its cache and
/// pins later fetches to that block. Valid only when that block replayed in full and matched its
/// header: then every cached entry is the state after it.
pub fn roll(backend: &SharedBackend, data: &BlockData, cache: &Cache) -> Result<(), String> {
    let db = backend.data();
    let mut accounts = alloy_primitives::map::AddressMap::default();
    for (address, info) in &cache.accounts {
        let info = info.clone().map(|mut i| {
            if i.code.is_none()
                && let Some(code) = cache.contracts.get(&i.code_hash)
            {
                i.code = Some(code.clone());
            }
            i
        });
        accounts.insert(*address, info);
    }
    db.extend_accounts(accounts);
    // Slot by slot: the block's writes update the cache without dropping other cached slots.
    for (address, slots) in &cache.storage {
        if slots.wiped {
            // Created and destroyed in the block: its storage is fetched again if read.
            continue;
        }
        for (key, value) in &slots.slots {
            db.insert_storage(*address, *key, *value);
        }
    }
    // The block's post-execution changes (withdrawals, request contracts) are not in the copied
    // state: drop those accounts so they are fetched again at the new pin.
    {
        use alloy_eips::{eip2935::HISTORY_STORAGE_ADDRESS, eip4788::BEACON_ROOTS_ADDRESS};
        use alloy_eips::{eip7002::WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS, eip7251::CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS};
        let mut stale = vec![HISTORY_STORAGE_ADDRESS, BEACON_ROOTS_ADDRESS, WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS, CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS, data.block.header.beneficiary];
        if let Some(w) = &data.block.withdrawals {
            stale.extend(w.iter().map(|w| w.address));
        }
        let mut accounts = db.write_accounts();
        let mut storage = db.write_storage();
        for a in stale {
            accounts.remove(&a);
            storage.remove(&a);
        }
    }
    backend.set_pinned_block(BlockId::hash(data.block.header.hash)).map_err(|e| e.to_string())?;
    let mut meta = db.meta();
    meta.block_number = data.number();
    meta.block_hash = Some(data.block.header.hash);
    db.set_meta(meta);
    Ok(())
}

/// What one rolled-forward block did.
#[derive(Clone, Debug)]
pub struct StepReport {
    pub number: u64,
    pub txs: usize,
    pub gas_used: u64,
    pub header_gas_used: u64,
    pub matches_header: bool,
    pub prefetch_ms: u64,
    pub replay_ms: u64,
    /// First transaction whose gas differs from the chain's receipt (only computed on a mismatch).
    pub first_divergence: Option<(usize, u64, u64)>,
}

/// Replays consecutive blocks, rolling one backend forward.
pub struct Replayer<'r> {
    rpc: &'r ChainRpc,
    backend: Option<SharedBackend>,
    next: u64,
}

impl<'r> Replayer<'r> {
    /// Starts at block (its parent is the first pin).
    pub fn new(rpc: &'r ChainRpc, first: u64) -> Self {
        assert!(first > 0);
        Self { rpc, backend: None, next: first }
    }

    pub fn next_block(&self) -> u64 {
        self.next
    }

    pub fn fetch_block(&self, number: u64) -> Result<BlockData, String> {
        let block: Block = self
            .rpc
            .rt
            .block_on(async { self.rpc.provider.get_block(BlockId::number(number)).full().await })
            .map_err(|e| format!("block {number}: {e}"))?
            .ok_or_else(|| format!("block {number} not found"))?;
        Ok(BlockData::new(block))
    }

    /// The backend, created pinned to data's parent on first use.
    pub fn backend_for(&mut self, data: &BlockData) -> SharedBackend {
        if let Some(b) = &self.backend {
            return b.clone();
        }
        let parent = data.block.header.parent_hash;
        let meta = BlockchainDbMeta::new(1, data.number() - 1).with_block_hash(parent);
        let be = SharedBackend::spawn_backend_thread(self.rpc.provider.clone(), BlockchainDb::new(meta, None), Some(BlockId::hash(parent)));
        self.backend = Some(be.clone());
        be
    }

    /// Replays the next block with the callback; on a header match rolls the backend forward.
    pub fn step(&mut self, on_tx: impl FnMut(&TxInfo, &[Log], &Cache) -> Next) -> Result<StepReport, String> {
        let data = self.fetch_block(self.next)?;
        self.step_data(&data, on_tx).map(|(r, _)| r)
    }

    /// As [Self::step] for an already fetched block; also returns the final accepted state.
    pub fn step_data(&mut self, data: &BlockData, mut on_tx: impl FnMut(&TxInfo, &[Log], &Cache) -> Next) -> Result<(StepReport, Option<Cache>), String> {
        assert_eq!(data.number(), self.next, "blocks must be consecutive");
        let be = self.backend_for(data);
        let t = Instant::now();
        let pre = prefetch(self.rpc, &be, data);
        let prefetch_ms = t.elapsed().as_millis() as u64;
        pre?;
        let mut gas = Vec::with_capacity(data.txs.len());
        let (summary, cache) = replay_block(&be, data, |info, logs, cache| {
            gas.push(info.gas_used);
            on_tx(info, logs, cache)
        })?;
        let matches = summary.matches_header == Some(true);
        let mut first_divergence = None;
        if !matches && summary.matches_header.is_some() {
            first_divergence = self.first_divergence(data.number(), &gas)?;
        }
        if matches
            && let Some(c) = &cache
        {
            roll(&be, data, c)?;
            self.next += 1;
        }
        let report = StepReport {
            number: data.number(),
            txs: data.txs.len(),
            gas_used: summary.gas_used,
            header_gas_used: data.block.header.gas_used,
            matches_header: matches,
            prefetch_ms,
            replay_ms: summary.replay_ms,
            first_divergence,
        };
        Ok((report, cache))
    }

    fn first_divergence(&self, number: u64, gas: &[u64]) -> Result<Option<(usize, u64, u64)>, String> {
        let receipts: Vec<serde_json::Value> = self
            .rpc
            .rt
            .block_on(async { self.rpc.provider.raw_request::<_, Vec<serde_json::Value>>("eth_getBlockReceipts".into(), (format!("0x{number:x}"),)).await })
            .map_err(|e| e.to_string())?;
        for (i, r) in receipts.iter().enumerate() {
            let g = u64::from_str_radix(r["gasUsed"].as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(0);
            if gas.get(i) != Some(&g) {
                return Ok(Some((i, gas.get(i).copied().unwrap_or(0), g)));
            }
        }
        Ok(None)
    }
}
