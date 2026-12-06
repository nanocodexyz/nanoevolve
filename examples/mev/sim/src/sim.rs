//! Block replay and strategy runs on evm2 over a forked database.
//!
//! A block is replayed on a fork of its parent, transaction by transaction, with Ethereum's block
//! rules. After any transaction (a trigger, such as a large swap) the accepted state is copied
//! into a fresh overlay, where a strategy is deployed, asked for a plan and the plan is executed
//! as the searcher's transactions. Nothing a strategy does reaches the replay.

use crate::fork::{ForkEnv, ForkedDatabase, SharedBackend};
use crate::strategy::Artifact;
use alloy_consensus::{Transaction as _, TxLegacy, transaction::Recovered};
use alloy_primitives::{Address, B256, Bytes, Log, TxKind, U256, address, b256};
use alloy_rpc_types_eth::Block;
use alloy_sol_types::{SolCall, SolEvent, sol};
use evm2::{
    BaseEvmTypes, Evm, EvmFeatures, ExecutionConfig, Precompiles, SpecId, TxResult, Version,
    block::{
        BlockExecutor,
        ethereum::{EthBlockExecutionCtx, EthBlockExecutor, EthBlockRules, EthReceiptBuilder},
    },
    env::BlockEnv,
    ethereum::ethereum_tx_registry,
    evm::{Cache, CacheDB, DbRef},
};
use serde::Serialize;
use std::{borrow::Cow, time::Instant};

sol! {
    struct Context {
        address executor;
        address searcher;
        uint256 gasPrice;
        address[] touched;
        bytes32 trigger;
    }
    struct Call {
        bytes data;
        uint256 gas;
    }
    function plan(Context ctx) external returns (Call[] memory);
    function balanceOf(address who) external view returns (uint256);
    event Note(string message);
}

/// The account that deploys the executor and strategy and sends the plan. It holds no code and
/// starts every run with SEARCHER_BALANCE.
pub const SEARCHER: Address = address!("0x5ea7c4e700000000000000000000000000000001");
pub const SEARCHER_BALANCE: u128 = 1_000 * 10u128.pow(18);
/// Titan builder's fee recipient (block.coinbase of the blocks it builds).
pub const TITAN: Address = address!("0x4838b106fce9647bdf1e7877bf73ce8b0bad5f97");
pub const WETH: Address = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");

/// Rules a run follows.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Gas the strategy's plan call may use (deterministic, instead of a wall-clock limit).
    pub plan_gas: u64,
    /// At most this many transactions per plan.
    pub max_txs: usize,
    /// A plan transaction whose gas is 0 gets its estimate * 1.3, capped here.
    pub max_tx_gas: u64,
    /// Priority fee the searcher pays per gas, in wei.
    pub tip: u128,
    /// Before the plan call, run it once on the node (debug_traceCall with the prestate tracer,
    /// at the parent block, with our contracts as overrides) and cache the state it reads: one
    /// round trip instead of one per cold read.
    pub remote_prefetch: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Self { plan_gas: 50_000_000, max_txs: 4, max_tx_gas: 15_000_000, tip: 1_000_000_000, remote_prefetch: true }
    }
}

/// A transaction of the replayed block, after it ran.
#[derive(Clone, Debug, Serialize)]
pub struct TxInfo {
    pub index: usize,
    pub hash: B256,
    pub from: Address,
    pub to: Option<Address>,
    pub status: bool,
    pub gas_used: u64,
    /// What the block's fee recipient gained from this transaction (priority fee plus direct
    /// transfers), in wei.
    pub coinbase_wei: U256,
    /// Addresses that emitted logs.
    pub touched: Vec<Address>,
    /// Pools that emitted a swap event (Uniswap V2/V3/V4, Balancer, Curve).
    pub swaps: Vec<Address>,
}

/// One strategy's run after one trigger.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Outcome {
    /// Change of the searcher's ETH + WETH over the plan's transactions, in wei (gas included).
    #[serde(serialize_with = "as_string")]
    pub profit_wei: i128,
    pub txs_sent: usize,
    pub txs_dropped: usize,
    pub txs_reverted: usize,
    pub gas_used: u64,
    pub plan_gas: u64,
    pub plan_ms: u64,
    /// What the plan paid the block's fee recipient (priority fees and direct transfers), in wei:
    /// its bid for inclusion.
    #[serde(serialize_with = "as_string_u")]
    pub coinbase_wei: U256,
    pub error: Option<String>,
    pub notes: Vec<String>,
    /// The plan's calldata, hex.
    pub plan: Vec<String>,
    /// Pools the plan's transactions swapped on.
    pub swaps: Vec<Address>,
    /// Gas each sent call used, in order; with the call's target and data, what a live sender signs.
    pub calls: Vec<(Address, Bytes, u64)>,
}

/// The transaction that competed for the same opportunity: the first one after the trigger
/// that swapped on a pool the plan swapped on, and what it paid the block's fee recipient.
#[derive(Clone, Debug, Serialize)]
pub struct Competitor {
    pub index: usize,
    pub hash: B256,
    pub from: Address,
    pub to: Option<Address>,
    #[serde(serialize_with = "as_string_u")]
    pub coinbase_wei: U256,
}

/// Finds the competitor of a plan among the transactions that ran after its trigger.
pub fn competitor<'a>(out: &Outcome, later: impl IntoIterator<Item = &'a TxInfo>) -> Option<Competitor> {
    if out.swaps.is_empty() {
        return None;
    }
    later.into_iter().find(|t| t.swaps.iter().any(|p| out.swaps.contains(p))).map(|t| Competitor {
        index: t.index,
        hash: t.hash,
        from: t.from,
        to: t.to,
        coinbase_wei: t.coinbase_wei,
    })
}

/// Share of the gross profit (what the plan kept plus what it paid the builder) that competitive
/// backruns pay builders, where the chance of landing is one half; and how fast that chance rises
/// around it. Atomic arbitrage on Ethereum mainnet typically pays builders most of its profit.
pub const MARKET_SHARE: f64 = 0.80;
pub const MARKET_SPREAD: f64 = 0.05;

/// The builder auction (Titan ranks bundles by what they pay it). Two parts:
/// - an observed competitor (the first later transaction on the same pools) sets a hard bar: the
///   plan lands only if it paid the fee recipient more;
/// - competitors that did not make it on chain are priced in as a market: the plan lands with
///   probability 1 / (1 + exp(-(s - MARKET_SHARE) / MARKET_SPREAD)), s being the share of its gross
///   profit it paid. The score is the expected profit, so bidding too little loses as surely as
///   bidding too much.
///
/// A plan that does not land costs nothing (bundles are all-or-nothing). Returns whether it lands
/// with probability at least one half, and its expected profit in wei.
pub fn auction_profit(out: &Outcome, competitor: Option<&Competitor>) -> (bool, i128) {
    if out.error.is_some() || out.txs_sent == 0 {
        return (false, 0);
    }
    if competitor.is_some_and(|c| out.coinbase_wei <= c.coinbase_wei) {
        return (false, 0);
    }
    if out.profit_wei <= 0 {
        // Landing a loss: count it (the market would happily include it).
        return (true, out.profit_wei);
    }
    let paid = f64::from(out.coinbase_wei);
    let kept = out.profit_wei as f64;
    let share = paid / (paid + kept);
    let p = 1.0 / (1.0 + (-(share - MARKET_SHARE) / MARKET_SPREAD).exp());
    (p >= 0.5, (kept * p) as i128)
}

fn as_string_u<S: serde::Serializer>(v: &U256, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&v.to_string())
}

fn as_string<S: serde::Serializer>(v: &i128, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&v.to_string())
}

impl Outcome {
    pub fn profit_eth(&self) -> f64 {
        self.profit_wei as f64 / 1e18
    }
}

/// Swap event topics.
const SWAP_TOPICS: [B256; 5] = [
    // Uniswap V2 Swap(address,uint256,uint256,uint256,uint256,address)
    b256!("0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822"),
    // Uniswap V3 Swap(address,address,int256,int256,uint160,uint128,int24)
    b256!("0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67"),
    // Uniswap V4 PoolManager Swap(bytes32,address,int128,int128,uint160,uint128,int24,uint24)
    b256!("0x40e9cecb9f5f1f1c5b9c97dec2917b7ee92e57ba5563708daca94dd84ad7112f"),
    // Balancer V2 Vault Swap(bytes32,address,address,uint256,uint256)
    b256!("0x2170c741c41531aec20e7c107c24eecfdd15e69c9bb0a8dd37b1840b9e0b207b"),
    // Curve TokenExchange(address,int128,uint256,int128,uint256)
    b256!("0x8b3e96f2b889fa771c53c981b40daf005f63f637f1869f707052d15a3dd97140"),
];

pub fn is_swap_topic(topic: &str) -> bool {
    topic.parse::<B256>().is_ok_and(|t| SWAP_TOPICS.contains(&t))
}

pub fn swap_pools(logs: &[Log]) -> Vec<Address> {
    let mut out = Vec::new();
    for log in logs {
        if log.topics().first().is_some_and(|t| SWAP_TOPICS.contains(t)) && !out.contains(&log.address) {
            out.push(log.address);
        }
    }
    out
}

fn touched(logs: &[Log]) -> Vec<Address> {
    let mut out = Vec::new();
    for log in logs {
        if !out.contains(&log.address) {
            out.push(log.address);
        }
    }
    out
}

/// A block with its transactions recovered, ready to replay.
pub struct BlockData {
    pub block: Block,
    pub env: ForkEnv,
    pub txs: Vec<Recovered<alloy_consensus::EthereumTxEnvelope<alloy_consensus::TxEip4844>>>,
    /// The block whose state the backend reads (the parent, unless planning on top of this block).
    pub state_hash: B256,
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
        let state_hash = block.header.parent_hash;
        Self { block, env, txs, state_hash }
    }

    pub fn number(&self) -> u64 {
        self.block.header.number
    }

    /// The environment of the next block as a builder would see it: number + 1, 12 s later, the
    /// next base fee, and Titan's fee recipient. For plans that land at the top of the next block.
    pub fn next_env(&self) -> BlockEnv {
        let h = &self.block.header;
        let mut b = self.env.block;
        b.number = U256::from(h.number + 1);
        b.timestamp = U256::from(h.timestamp + 12);
        let next = alloy_eips::eip1559::BaseFeeParams::ethereum().next_block_base_fee(h.gas_used, h.gas_limit, h.base_fee_per_gas.unwrap_or_default());
        b.basefee = U256::from(next);
        b.beneficiary = TITAN;
        b
    }

    pub fn index_of(&self, hash: B256) -> Option<usize> {
        self.txs.iter().position(|tx| *tx.inner().tx_hash() == hash)
    }
}

/// What a replay callback decides after a transaction.
pub enum Next {
    Continue,
    Stop,
}

/// The result of replaying a block (or part of it).
#[derive(Clone, Debug, Default, Serialize)]
pub struct ReplaySummary {
    pub executed: usize,
    pub gas_used: u64,
    /// Whether the whole block ran and its gas matched the header.
    pub matches_header: Option<bool>,
    pub replay_ms: u64,
}

/// Replays data's block on backend (pinned to the parent block), calling on_tx after each
/// transaction with its info and the accepted state so far. If the whole block runs, its
/// post-execution changes run as well and the final accepted state is returned.
pub fn replay(backend: &SharedBackend, data: &BlockData, mut on_tx: impl FnMut(&TxInfo, &Cache) -> Next) -> Result<(ReplaySummary, Option<Cache>), String> {
    let start = Instant::now();
    let env = &data.env;
    let header = &data.block.header;
    let evm = Evm::<'static, BaseEvmTypes>::new(
        env.spec_id,
        env.block,
        ethereum_tx_registry(env.spec_id),
        ForkedDatabase::new(backend.clone()),
        Precompiles::base(env.spec_id),
    );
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
        let mut logs = Vec::new();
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
        let info = TxInfo {
            index,
            hash: *tx.inner().tx_hash(),
            from: tx.signer(),
            to: tx.inner().to(),
            status,
            gas_used: out.tx_gas_used(),
            coinbase_wei: after.saturating_sub(before),
            touched: touched(&logs),
            swaps: swap_pools(&logs),
        };
        if let Next::Stop = on_tx(&info, &executor.evm.overlay_db().cache) {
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

fn balance<T: evm2::config::EvmTypes>(evm: &mut Evm<'_, T>, who: Address) -> U256 {
    evm.read_account_info(&who).ok().flatten().map(|a| a.balance).unwrap_or_default()
}

/// Runs artifact on the accepted state cache, right after the trigger info.
pub fn run_strategy(
    backend: &SharedBackend,
    data: &BlockData,
    block: &BlockEnv,
    cache: &Cache,
    info: &TxInfo,
    artifact: &Artifact,
    limits: &Limits,
) -> Outcome {
    match run_strategy_inner(backend, data, block, cache, info, artifact, limits) {
        Ok(o) => o,
        Err(e) => Outcome { error: Some(e), ..Default::default() },
    }
}

type ForkOverlay = CacheDB<DbRef<SharedBackend>>;

fn overlay(backend: &SharedBackend, cache: Cache) -> ForkOverlay {
    let mut db = CacheDB::new(DbRef::new(backend.clone()));
    db.cache = cache;
    db
}

fn evm_with(spec: SpecId, block: BlockEnv, db: ForkOverlay, relaxed: bool) -> Evm<'static, BaseEvmTypes> {
    if !relaxed {
        return Evm::new(spec, block, ethereum_tx_registry(spec), db, Precompiles::base(spec));
    }
    // The plan call: a large gas budget, no transaction gas cap, no block gas check.
    let mut version = Version::new(spec);
    version.tx_gas_limit_cap = u64::MAX;
    version.tx_total_gas_cap = u64::MAX;
    version.features.remove(EvmFeatures::BLOCK_GAS_LIMIT_CHECK);
    let mut block = block;
    block.gas_limit = U256::from(u64::MAX);
    Evm::new_with_execution_config(ExecutionConfig::for_spec_and_version(spec, version), spec, block, ethereum_tx_registry(spec), db, Precompiles::base(spec))
}

fn legacy_tx(nonce: u64, to: TxKind, input: Bytes, gas: u64, gas_price: u128) -> Recovered<evm2::ethereum::TxEnvelope> {
    let tx = TxLegacy { chain_id: Some(1), nonce, gas_price, gas_limit: gas, to, value: U256::ZERO, input };
    Recovered::new_unchecked(evm2::ethereum::TxEnvelope::Legacy(tx), SEARCHER)
}

fn nonce_of(evm: &mut Evm<'_, BaseEvmTypes>) -> u64 {
    evm.read_account_info(&SEARCHER).ok().flatten().map(|a| a.nonce).unwrap_or(0)
}

/// The searcher's ETH + WETH.
fn wealth(evm: &mut Evm<'_, BaseEvmTypes>, basefee: u128) -> Result<U256, String> {
    let eth = balance(evm, SEARCHER);
    let nonce = nonce_of(evm);
    let call = balanceOfCall { who: SEARCHER }.abi_encode();
    let tx = legacy_tx(nonce, TxKind::Call(WETH), call.into(), 100_000, basefee);
    let r = evm.call_tx(&tx).map_err(|e| format!("weth balance: {e}"))?;
    if !r.status || r.output.len() < 32 {
        return Err("weth balance call failed".into());
    }
    Ok(eth + U256::from_be_slice(&r.output[..32]))
}

fn deploy(evm: &mut Evm<'_, BaseEvmTypes>, initcode: &Bytes, gas_price: u128, what: &str) -> Result<Address, String> {
    let nonce = nonce_of(evm);
    let tx = legacy_tx(nonce, TxKind::Create, initcode.clone(), 15_000_000, gas_price);
    let r = evm.transact(&tx).map_err(|e| format!("deploy {what}: {e}"))?.commit();
    match (r.status, r.created_address) {
        (true, Some(a)) => Ok(a),
        _ => Err(format!("deploy {what} failed: {}", revert_reason(&r))),
    }
}

pub fn revert_reason(r: &TxResult<BaseEvmTypes>) -> String {
    use alloy_sol_types::{Revert, SolError};
    if let Ok(rev) = Revert::abi_decode(&r.output) {
        return rev.reason;
    }
    if r.output.is_empty() { format!("{:?}", r.stop) } else { format!("0x{}", alloy_primitives::hex::encode(&r.output[..r.output.len().min(68)])) }
}

fn run_strategy_inner(
    backend: &SharedBackend,
    data: &BlockData,
    block: &BlockEnv,
    cache: &Cache,
    info: &TxInfo,
    artifact: &Artifact,
    limits: &Limits,
) -> Result<Outcome, String> {
    let spec = data.env.spec_id;
    let block = *block;
    let basefee: u128 = block.basefee.to();
    let gas_price = basefee + limits.tip;

    // 1. Fund the searcher and deploy the executor and the strategy (not counted).
    let mut base = cache.clone();
    let mut searcher = base.accounts.get(&SEARCHER).cloned().flatten().unwrap_or_default();
    searcher.balance = U256::from(SEARCHER_BALANCE);
    base.accounts.insert(SEARCHER, Some(searcher));
    let mut evm = evm_with(spec, block, overlay(backend, base.clone()), false);
    let executor = deploy(&mut evm, &artifact.executor, basefee, "executor")?;
    let strategy = deploy(&mut evm, &artifact.strategy, basefee, "strategy")?;
    // The EVM's accepted overlay holds only the deployments: layer it over the trigger's state.
    let mut deployed = base;
    deployed.merge(evm.overlay_db().cache.clone());
    drop(evm);

    // 2. Ask for a plan on a throwaway copy, with a gas budget instead of a time limit.
    let mut out = Outcome::default();
    let mut planner = evm_with(spec, block, overlay(backend, deployed.clone()), true);
    let ctx = Context { executor, searcher: SEARCHER, gasPrice: U256::from(gas_price), touched: info.touched.clone(), trigger: info.hash };
    let input: Bytes = planCall { ctx }.abi_encode().into();
    if limits.remote_prefetch {
        remote_prefetch(backend, data, &deployed, &[executor, strategy], strategy, &input, limits.plan_gas);
    }
    let nonce = nonce_of(&mut planner);
    let tx = legacy_tx(nonce, TxKind::Call(strategy), input, limits.plan_gas, basefee);
    let t = Instant::now();
    if std::env::var_os("MEVSIM_DEBUG").is_some() {
        eprintln!("debug: plan for trigger {} {}", info.index, info.hash);
    }
    let r = planner.call_tx(&tx).map_err(|e| format!("plan: {e}"))?;
    out.plan_ms = t.elapsed().as_millis() as u64;
    out.plan_gas = r.total_gas_spent;
    for log in &r.logs {
        if log.address == strategy
            && let Ok(n) = Note::decode_log_data(&log.data)
        {
            out.notes.push(n.message);
        }
    }
    if !r.status {
        return Err(format!("plan reverted: {}", revert_reason(&r)));
    }
    let calls = planCall::abi_decode_returns(&r.output).map_err(|e| format!("plan output: {e}"))?;
    drop(planner);

    if std::env::var_os("MEVSIM_DEBUG").is_some() {
        eprintln!("debug: plan done for trigger {} gas {} ms {}", info.index, r.total_gas_spent, out.plan_ms);
    }
    // 3. Send the plan from the searcher on the deployed state and measure ETH + WETH.
    let mut evm = evm_with(spec, block, overlay(backend, deployed), false);
    let before = wealth(&mut evm, basefee)?;
    let coinbase_before = balance(&mut evm, block.beneficiary);
    for call in calls.into_iter().take(limits.max_txs) {
        out.plan.push(format!("{}", call.data));
        let nonce = nonce_of(&mut evm);
        let mut gas: u64 = u64::try_from(call.gas).unwrap_or(u64::MAX).min(limits.max_tx_gas);
        if gas == 0 {
            // Estimate: dry-run with the cap; a revert drops the tx (no cost), like a bundle.
            let probe = legacy_tx(nonce, TxKind::Call(executor), call.data.clone(), limits.max_tx_gas, gas_price);
            let r = evm.call_tx(&probe).map_err(|e| format!("estimate: {e}"))?;
            if !r.status {
                out.txs_dropped += 1;
                out.notes.push(format!("dropped: {}", revert_reason(&r)));
                continue;
            }
            gas = (r.total_gas_spent * 13 / 10).min(limits.max_tx_gas);
        }
        let tx = legacy_tx(nonce, TxKind::Call(executor), call.data.clone(), gas, gas_price);
        let r = evm.transact(&tx).map_err(|e| format!("send: {e}"))?.commit();
        out.txs_sent += 1;
        out.gas_used += r.total_gas_spent.saturating_sub(r.refunded);
        out.calls.push((executor, call.data, r.total_gas_spent.saturating_sub(r.refunded)));
        for p in swap_pools(&r.logs) {
            if !out.swaps.contains(&p) {
                out.swaps.push(p);
            }
        }
        if !r.status {
            out.txs_reverted += 1;
            out.notes.push(format!("reverted: {}", revert_reason(&r)));
        }
    }
    let after = wealth(&mut evm, basefee)?;
    out.coinbase_wei = balance(&mut evm, block.beneficiary).saturating_sub(coinbase_before);
    out.profit_wei = if after >= before { i128::try_from(after - before).unwrap_or(i128::MAX) } else { -i128::try_from(before - after).unwrap_or(i128::MAX) };
    Ok(out)
}

/// Runs the call on the node at the parent block and caches every account and slot it read
/// (values at the pin, so they are exact for the backend). Our own contracts go in as state
/// overrides. Reads the local run makes beyond these are fetched as usual.
fn remote_prefetch(backend: &SharedBackend, data: &BlockData, deployed: &Cache, ours: &[Address], to: Address, input: &Bytes, gas: u64) -> usize {
    use serde_json::{Value, json};
    let Some((provider, handle)) = crate::chain::REMOTE.get() else { return 0 };
    // Everything the local state holds goes in as overrides, so the node runs the call on the
    // state right after the trigger (plus our contracts), not on the parent's.
    let mut overrides = serde_json::Map::new();
    for (a, info) in &deployed.accounts {
        let Some(info) = info else { continue };
        let mut o = serde_json::Map::new();
        o.insert("balance".into(), json!(format!("{:#x}", info.balance)));
        o.insert("nonce".into(), json!(format!("{:#x}", info.nonce)));
        if ours.contains(a) {
            let code = info.code.clone().or_else(|| deployed.contracts.get(&info.code_hash).cloned());
            if let Some(code) = code {
                o.insert("code".into(), json!(format!("0x{}", alloy_primitives::hex::encode(code.original_bytes()))));
            }
        }
        if let Some(st) = deployed.storage.get(a)
            && !st.slots.is_empty()
        {
            let diff: serde_json::Map<String, Value> = st.slots.iter().map(|(k, v)| (format!("{:#066x}", k), json!(format!("{:#066x}", v)))).collect();
            o.insert("stateDiff".into(), Value::Object(diff));
        }
        overrides.insert(format!("{a}"), Value::Object(o));
    }
    overrides.insert(format!("{SEARCHER}"), json!({"balance": format!("{:#x}", U256::from(SEARCHER_BALANCE))}));
    let call = json!({"from": SEARCHER, "to": to, "data": input, "gas": format!("{gas:#x}")});
    let parent = data.state_hash;
    let opts = json!({"tracer": "prestateTracer", "stateOverrides": overrides});
    let provider = provider.clone();
    let fut = async move {
        use alloy_provider::Provider;
        provider.raw_request::<_, Value>("debug_traceCall".into(), (call, parent, opts)).await
    };
    let result = match tokio::runtime::Handle::try_current() {
        Ok(_) => std::thread::scope(|s| s.spawn(|| handle.block_on(fut)).join().ok()),
        Err(_) => Some(handle.block_on(fut)),
    };
    let debug = std::env::var_os("MEVSIM_DEBUG").is_some();
    let accounts = match result {
        Some(Ok(Value::Object(accounts))) => accounts,
        other => {
            if debug {
                eprintln!("debug: remote prefetch failed: {}", format!("{other:?}").chars().take(300).collect::<String>());
            }
            return 0;
        }
    };
    let db = backend.data();
    let mut n = 0;
    for (address, acc) in &accounts {
        let Ok(address) = address.parse::<Address>() else { continue };
        if ours.contains(&address) || address == SEARCHER {
            continue;
        }
        // Overridden values are local state, not the pin's: never cache them as remote state.
        let local = deployed.accounts.get(&address).is_some_and(Option::is_some);
        let local_slots = deployed.storage.get(&address);
        let hex_u = |v: Option<&Value>| v.and_then(Value::as_str).and_then(|s| U256::from_str_radix(s.trim_start_matches("0x"), 16).ok());
        if !local && db.account(&address).is_none() {
            let balance = hex_u(acc.get("balance")).unwrap_or_default();
            let nonce = acc.get("nonce").and_then(Value::as_u64).unwrap_or(0);
            let code: Bytes = acc.get("code").and_then(Value::as_str).and_then(|c| c.parse().ok()).unwrap_or_default();
            let info = (!(balance.is_zero() && nonce == 0 && code.is_empty()))
                .then(|| evm2::AccountInfo::default().with_balance(balance).with_nonce(nonce).with_code(evm2::bytecode::Bytecode::from_stored(code)));
            db.insert_account(address, info);
            n += 1;
        }
        if let Some(Value::Object(storage)) = acc.get("storage") {
            for (k, v) in storage {
                let (Ok(k), Some(v)) = (U256::from_str_radix(k.trim_start_matches("0x"), 16), hex_u(Some(v))) else { continue };
                if local_slots.is_some_and(|st| st.slots.contains_key(&k)) {
                    continue;
                }
                if db.storage(&address, &k.into()).is_none() {
                    db.insert_storage(address, k.into(), v.into());
                    n += 1;
                }
            }
        }
    }
    if debug {
        eprintln!("debug: remote prefetch cached {n} entries from {} accounts", accounts.len());
    }
    n
}
