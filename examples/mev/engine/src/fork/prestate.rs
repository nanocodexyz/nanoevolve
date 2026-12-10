//! Predicts the remote state a block reads, so it can be fetched in a few JSON-RPC batches
//! instead of one blocking round trip per cold read.
//!
//! The exact prestate comes from `debug_traceBlockByNumber` with the `prestateTracer` when the
//! endpoint serves it. Otherwise each transaction's `eth_createAccessList` against the pinned
//! state names the accounts and slots it touches; those keys are then fetched in batches.

use crate::fork::{ForkError, ForkResult, backend::account_from_parts};
use alloy_eips::{BlockId, BlockNumberOrTag};
use alloy_primitives::{
    Address, B256, Bytes, U256,
    map::{AddressMap, AddressSet, HashSet},
};
use alloy_provider::{DynProvider, Network, Provider};
use evm2::{evm::AccountInfo, interpreter::Word};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use std::{borrow::Cow, sync::Arc};

/// `eth_createAccessList` calls per JSON-RPC batch; each one executes a transaction.
const ACCESS_LIST_BATCH_SIZE: usize = 50;

/// `eth_createAccessList` batches in flight at once.
const ACCESS_LIST_CONCURRENCY: usize = 8;

/// Remote state a block is predicted to read.
#[derive(Debug)]
pub(crate) enum Prediction {
    /// Exact values from a prestate trace.
    State { accounts: Vec<(Address, Option<AccountInfo>)>, slots: Vec<(Address, Word, Word)> },
    /// Keys from access lists, still to be fetched.
    Keys { accounts: Vec<Address>, slots: Vec<(Address, Word)> },
}

/// Predicts the state `block`'s transactions read from the state at `state_block`.
pub(crate) async fn predict<N: Network>(
    provider: &DynProvider<N>,
    block: BlockId,
    state_block: BlockId,
    db: crate::fork::BlockchainDb,
) -> ForkResult<Prediction> {
    // A prestate trace holds the state before `block`: usable only when the pin is its parent.
    // Resolve `block` once and trace that exact hash, so a tag or number cannot move between the
    // check and the trace.
    let Some(hash) = block_with_parent(provider, block, state_block).await else {
        tracing::debug!(target: "evm2::fork", "pinned block is not the parent, predicting with access lists");
        return access_lists(provider, block, state_block).await;
    };
    let block = BlockId::hash(hash);
    match trace_prestate(provider, block, state_block, &db).await {
        Ok(prediction) => return Ok(prediction),
        Err(err) => {
            tracing::debug!(target: "evm2::fork", %err, "prestate trace unavailable, predicting with access lists");
        }
    }
    access_lists(provider, block, state_block).await
}

/// Resolves `block` and returns its hash if `state_block` is its parent. A tag cannot be checked
/// and counts as not.
async fn block_with_parent<N: Network>(provider: &DynProvider<N>, block: BlockId, state_block: BlockId) -> Option<B256> {
    let method = match block {
        BlockId::Hash(_) => "eth_getBlockByHash",
        BlockId::Number(_) => "eth_getBlockByNumber",
    };
    let header = provider.raw_request::<_, Value>(Cow::Borrowed(method), (block_param(block), false)).await.ok()?;
    let hash_field = |field: &str| header.get(field)?.as_str()?.parse::<B256>().ok();
    let hash = hash_field("hash")?;
    if let BlockId::Hash(pinned) = block
        && pinned.block_hash != hash
    {
        return None;
    }
    let is_parent = match state_block {
        BlockId::Hash(pinned) => hash_field("parentHash") == Some(pinned.block_hash),
        BlockId::Number(BlockNumberOrTag::Number(number)) => header.get("number").and_then(parse_u64) == Some(number + 1),
        BlockId::Number(_) => false,
    };
    is_parent.then_some(hash)
}

/// Reads the block's prestate trace, keeping each account's and slot's first value: the value
/// before the block.
///
/// The trace is requested without code (code is most of its size); the code of accounts not
/// cached yet is then fetched with concurrent eth_getCode calls at the parent.
async fn trace_prestate<N: Network>(
    provider: &DynProvider<N>,
    block: BlockId,
    state_block: BlockId,
    db: &crate::fork::BlockchainDb,
) -> Result<Prediction, alloy_provider::transport::TransportError> {
    let method = match block {
        BlockId::Hash(_) => "debug_traceBlockByHash",
        BlockId::Number(_) => "debug_traceBlockByNumber",
    };
    let traces = provider
        .raw_request::<_, Vec<Value>>(
            Cow::Borrowed(method),
            (block_param(block), json!({ "tracer": "prestateTracer", "tracerConfig": { "disableCode": true } })),
        )
        .await?;
    let mut accounts = AddressMap::<Option<AccountInfo>>::default();
    let mut slots = Vec::new();
    let mut seen_slots = HashSet::<(Address, Word)>::default();
    for trace in &traces {
        let Some(result) = trace.get("result").and_then(Value::as_object) else { continue };
        for (address, account) in result {
            let Ok(address) = address.parse::<Address>() else { continue };
            accounts.entry(address).or_insert_with(|| {
                let balance = account.get("balance").and_then(parse_u256).unwrap_or_default();
                let nonce = account.get("nonce").and_then(parse_u64).unwrap_or_default();
                // Keep balance=0/nonce=0 accounts as Some so disableCode contracts still get eth_getCode below.
                Some(AccountInfo { balance, nonce, ..Default::default() })
            });
            let Some(storage) = account.get("storage").and_then(Value::as_object) else { continue };
            for (slot, value) in storage {
                if let Ok(slot) = slot.parse::<B256>()
                    && let Some(value) = parse_u256(value)
                    && seen_slots.insert((address, slot.into()))
                {
                    slots.push((address, slot.into(), value));
                }
            }
        }
    }
    // Drop accounts already cached in db (preserve their cached code) and fetch code for all uncached ones,
    // including balance=0/nonce=0 contracts whose code was omitted by disableCode.
    accounts.retain(|address, _| db.account(address).is_none());
    let missing: Vec<Address> = accounts.keys().copied().collect();
    let state = block_param(state_block);
    let codes: Vec<(Address, Option<Bytes>)> = stream::iter(missing)
        .map(|address| {
            let state = state.clone();
            async move {
                let code = provider.raw_request::<_, Bytes>(Cow::Borrowed("eth_getCode"), (address, state)).await.ok();
                (address, code)
            }
        })
        .buffer_unordered(64)
        .collect()
        .await;
    for (address, code) in codes {
        let Some(code) = code else {
            // Unknown code: leave the account to a normal fetch.
            accounts.remove(&address);
            continue;
        };
        if let Some(Some(info)) = accounts.get(&address) {
            let (balance, nonce) = (info.balance, info.nonce);
            accounts.insert(address, account_from_parts(balance, nonce, code));
        }
    }
    Ok(Prediction::State { accounts: accounts.into_iter().collect(), slots })
}

/// Collects the keys every transaction of the block touches, from `eth_createAccessList` run
/// against the state at `state_block`.
async fn access_lists<N: Network>(provider: &DynProvider<N>, block: BlockId, state_block: BlockId) -> ForkResult<Prediction> {
    let method = match block {
        BlockId::Hash(_) => "eth_getBlockByHash",
        BlockId::Number(_) => "eth_getBlockByNumber",
    };
    let response = provider
        .raw_request::<_, Value>(Cow::Borrowed(method), (block_param(block), true))
        .await
        .map_err(|err| ForkError::GetFullBlock(block, Arc::new(err)))?;
    if response.is_null() {
        return Err(ForkError::BlockNotFound(block));
    }
    let mut accounts = AddressSet::default();
    if let Some(miner) = response.get("miner").and_then(parse_address) {
        accounts.insert(miner);
    }
    let requests = response
        .get("transactions")
        .and_then(Value::as_array)
        .map(|txs| {
            txs.iter()
                .map(|tx| {
                    accounts.extend(["from", "to"].iter().filter_map(|field| tx.get(*field).and_then(parse_address)));
                    call_request(tx)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let state_block = block_param(state_block);
    let chunks = requests.chunks(ACCESS_LIST_BATCH_SIZE).map(<[Value]>::to_vec).collect::<Vec<_>>();
    let results = stream::iter(chunks)
        .map(|chunk| create_access_lists(provider, chunk, state_block.clone()))
        .buffer_unordered(ACCESS_LIST_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;
    let mut slots = HashSet::<(Address, Word)>::default();
    for result in results {
        for list in result.map_err(|err| ForkError::CreateAccessList(Arc::new(err)))? {
            let Some(items) = list.get("accessList").and_then(Value::as_array) else { continue };
            for item in items {
                let Some(address) = item.get("address").and_then(parse_address) else { continue };
                accounts.insert(address);
                for key in item.get("storageKeys").and_then(Value::as_array).into_iter().flatten() {
                    if let Some(key) = key.as_str().and_then(|key| key.parse::<B256>().ok()) {
                        slots.insert((address, key.into()));
                    }
                }
            }
        }
    }
    Ok(Prediction::Keys { accounts: accounts.into_iter().collect(), slots: slots.into_iter().collect() })
}

/// Sends one batch of `eth_createAccessList` calls. A call that fails, such as a transaction
/// that reverts against the pinned state, only loses its own prediction.
async fn create_access_lists<N: Network>(
    provider: &DynProvider<N>,
    requests: Vec<Value>,
    state_block: Value,
) -> Result<Vec<Value>, alloy_provider::transport::TransportError> {
    let client = provider.client();
    let mut batch = alloy_rpc_client::BatchRequest::new(client);
    let mut waiters = Vec::with_capacity(requests.len());
    for request in requests {
        waiters.push(batch.add_call::<_, Value>("eth_createAccessList", &(request, state_block.clone()))?);
    }
    batch.send().await?;
    let mut lists = Vec::with_capacity(waiters.len());
    for waiter in waiters {
        if let Ok(list) = waiter.await {
            lists.push(list);
        }
    }
    Ok(lists)
}

/// Builds an `eth_call`-style request from a transaction, without nonce and fee fields so the
/// call runs against the pinned state whatever ran before it in the block.
fn call_request(tx: &Value) -> Value {
    let mut request = serde_json::Map::new();
    for field in ["from", "to", "input", "value", "gas", "accessList", "authorizationList"] {
        if let Some(value) = tx.get(field).filter(|value| !value.is_null()) {
            request.insert(field.to_string(), value.clone());
        }
    }
    Value::Object(request)
}

fn block_param(block: BlockId) -> Value {
    match block {
        BlockId::Hash(hash) => json!(hash.block_hash),
        BlockId::Number(number) => json!(number),
    }
}

fn parse_address(value: &Value) -> Option<Address> {
    value.as_str()?.parse().ok()
}

fn parse_u256(value: &Value) -> Option<U256> {
    match value {
        Value::String(value) => value.parse().ok(),
        Value::Number(value) => value.as_u64().map(U256::from),
        _ => None,
    }
}

fn parse_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(value) => value.as_u64(),
        Value::String(value) => u64::from_str_radix(value.trim_start_matches("0x"), 16).ok(),
        _ => None,
    }
}

/// Summary of a live prestate prefetch round-trip.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BundlePrestateStats {
    pub used_trace_call_many: bool,
    pub accounts_seeded: usize,
    pub slots_seeded: usize,
    pub codes_fetched: usize,
}

/// Extracted `head`-pinned accounts and storage slots from one or more `prestateTracer` maps.
#[derive(Debug, Default)]
pub struct PrestatePatch {
    pub accounts: AddressMap<(U256, u64)>,
    pub slots: Vec<(Address, Word, Word)>,
    seen_slots: HashSet<(Address, Word)>,
    victim_accounts: AddressSet,
}

impl PrestatePatch {
    /// Merges a standalone `head`-pinned `prestateTracer` account map (e.g. from `debug_traceCall`
    /// or the first tx of `debug_traceCallMany`).
    pub fn merge_head_map(&mut self, map: &serde_json::Map<String, Value>, skip_override_addr: Option<Address>, is_victim: bool) {
        for (addr_s, acct) in map {
            let Ok(addr) = addr_s.parse::<Address>() else { continue };
            if is_victim {
                self.victim_accounts.insert(addr);
            }
            if skip_override_addr != Some(addr) {
                let bal = acct.get("balance").and_then(parse_u256).unwrap_or(U256::ZERO);
                let nonce = acct.get("nonce").and_then(parse_u64).unwrap_or(0);
                self.accounts.entry(addr).or_insert((bal, nonce));
            }
            if let Some(st) = acct.get("storage").and_then(Value::as_object) {
                for (slot_s, val_v) in st {
                    let (Ok(slot_b), Some(val_b)) =
                        (slot_s.parse::<B256>(), val_v.as_str().and_then(|s| s.parse::<B256>().ok()))
                    else {
                        continue;
                    };
                    let slot: Word = slot_b.into();
                    if self.seen_slots.insert((addr, slot)) {
                        self.slots.push((addr, slot, val_b.into()));
                    }
                }
            }
        }
    }

    /// Merges the second tx (`arb`) prestate map from a `[victim, arb]` `debug_traceCallMany` bundle.
    ///
    /// Because `arb` runs AFTER `victim`, any account or storage slot already touched by `victim`
    /// carries post-victim state in `arb_map` and MUST NOT overwrite `head` state. Every account
    /// or storage slot NOT touched by `victim` still has its exact `head` value and is safely seeded.
    pub fn merge_post_victim_arb_map(&mut self, map: &serde_json::Map<String, Value>, skip_override_addr: Option<Address>) {
        for (addr_s, acct) in map {
            let Ok(addr) = addr_s.parse::<Address>() else { continue };
            if skip_override_addr != Some(addr) && !self.victim_accounts.contains(&addr) {
                let bal = acct.get("balance").and_then(parse_u256).unwrap_or(U256::ZERO);
                let nonce = acct.get("nonce").and_then(parse_u64).unwrap_or(0);
                self.accounts.entry(addr).or_insert((bal, nonce));
            }
            if let Some(st) = acct.get("storage").and_then(Value::as_object) {
                for (slot_s, val_v) in st {
                    let (Ok(slot_b), Some(val_b)) =
                        (slot_s.parse::<B256>(), val_v.as_str().and_then(|s| s.parse::<B256>().ok()))
                    else {
                        continue;
                    };
                    let slot: Word = slot_b.into();
                    if self.seen_slots.insert((addr, slot)) {
                        self.slots.push((addr, slot, val_b.into()));
                    }
                }
            }
        }
    }

    /// Parses one `debug_traceCallMany` result `[[victim_map, arb_map]]` for a `[victim, arb]` bundle.
    /// Returns `true` if a valid bundle trace array was parsed.
    pub fn merge_trace_call_many_bundle(&mut self, result: &Value, skip_override_addr: Option<Address>) -> bool {
        let Some(bundles) = result.as_array() else { return false };
        let Some(bundle) = bundles.first().and_then(Value::as_array) else { return false };
        let Some(victim_map) = bundle.first().and_then(Value::as_object) else { return false };
        // Always merge victim (index 0) FIRST so victim_accounts and seen_slots record every
        // account and slot mutated or read by victim with its exact head value.
        self.merge_head_map(victim_map, skip_override_addr, true);
        if let Some(arb_map) = bundle.get(1).and_then(Value::as_object) {
            self.merge_post_victim_arb_map(arb_map, skip_override_addr);
        }
        true
    }
}

fn apply_patch_to_db(
    rpc: &crate::state::discovery::ChainRpc,
    block_hex: &str,
    patch: PrestatePatch,
    code_cache: &mut AddressMap<Bytes>,
    db: &crate::fork::BlockchainDb,
    used_trace_call_many: bool,
) -> BundlePrestateStats {
    let need_code: Vec<Address> = patch
        .accounts
        .keys()
        .copied()
        .filter(|a| !code_cache.contains_key(a) && db.account(a).is_none())
        .collect();
    let codes_fetched = need_code.len();
    if !need_code.is_empty() {
        let code_reqs: Vec<(&str, Value)> = need_code
            .iter()
            .map(|a| ("eth_getCode", json!([format!("{a:#x}"), block_hex])))
            .collect();
        for (addr, resp) in need_code.into_iter().zip(rpc.batch(code_reqs)) {
            if let Some(bytes) = resp.as_ref().and_then(crate::state::discovery::hex_value) {
                code_cache.insert(addr, Bytes::from(bytes));
            }
        }
    }

    let mut accounts_seeded = 0usize;
    for (addr, (bal, nonce)) in patch.accounts {
        if db.account(&addr).is_none()
            && let Some(code) = code_cache.get(&addr)
        {
            db.insert_account(addr, account_from_parts(bal, nonce, code.clone()));
            accounts_seeded += 1;
        }
    }
    let mut slots_seeded = 0usize;
    for (addr, slot, val) in patch.slots {
        if db.storage(&addr, &slot).is_none() {
            db.insert_storage(addr, slot, val);
            slots_seeded += 1;
        }
    }
    BundlePrestateStats {
        used_trace_call_many,
        accounts_seeded,
        slots_seeded,
        codes_fetched,
    }
}

/// Batched `debug_traceCall` with `prestateTracer` (`disableCode: true`) against `block`.
/// Used for standalone TOB calls, victim prestate fetches, and fallback when `debug_traceCallMany`
/// is unsupported by the RPC endpoint.
pub fn prefetch_prestate_calls(
    rpc: &crate::state::discovery::ChainRpc,
    block: u64,
    calls: &[(Value, Option<Value>)],
    skip_override_addr: Option<Address>,
    code_cache: &mut AddressMap<Bytes>,
    db: &crate::fork::BlockchainDb,
) -> BundlePrestateStats {
    if calls.is_empty() {
        return BundlePrestateStats::default();
    }
    let block_hex = format!("0x{block:x}");
    let reqs: Vec<(&str, Value)> = calls
        .iter()
        .map(|(call, overrides)| {
            let mut cfg = json!({"tracer": "prestateTracer", "tracerConfig": {"disableCode": true}});
            if let Some(ov) = overrides {
                cfg["stateOverrides"] = ov.clone();
            }
            ("debug_traceCall", json!([call, block_hex, cfg]))
        })
        .collect();
    let resps = rpc.batch(reqs);
    let mut patch = PrestatePatch::default();
    for map in resps.into_iter().flatten().filter_map(|v| match v {
        Value::Object(m) => Some(m),
        _ => None,
    }) {
        patch.merge_head_map(&map, skip_override_addr, false);
    }
    apply_patch_to_db(rpc, &block_hex, patch, code_cache, db, false)
}

/// Prefetches exact `head` accounts and storage slots for a batch of `[victim, arb_cand_i]`
/// backrun bundles in ONE JSON-RPC batch of `debug_traceCallMany` calls (plus optional standalone
/// `debug_traceCall` probes such as `WETH.balanceOf`).
///
/// Tracing `arb_cand_i` AFTER `victim` avoids early `InsufficientProfit` reverts and discovers
/// post-victim ticks/storage slots while preserving exact `head` values in `db`. Gracefully
/// falls back to `prefetch_prestate_calls` if the RPC rejects `debug_traceCallMany`.
#[allow(clippy::too_many_arguments)]
pub fn prefetch_prestate_bundle(
    rpc: &crate::state::discovery::ChainRpc,
    block: u64,
    victim_call: &Value,
    arb_calls: &[Value],
    state_overrides: Option<&Value>,
    extra_calls: &[(Value, Option<Value>)],
    skip_override_addr: Option<Address>,
    code_cache: &mut AddressMap<Bytes>,
    db: &crate::fork::BlockchainDb,
) -> BundlePrestateStats {
    if arb_calls.is_empty() && extra_calls.is_empty() {
        return BundlePrestateStats::default();
    }
    if arb_calls.is_empty() {
        return prefetch_prestate_calls(rpc, block, extra_calls, skip_override_addr, code_cache, db);
    }
    let block_hex = format!("0x{block:x}");
    let mut reqs: Vec<(&str, Value)> = Vec::with_capacity(arb_calls.len() + extra_calls.len());
    for arb_call in arb_calls {
        let mut cfg = json!({
            "tracer": "prestateTracer",
            "tracerConfig": { "disableCode": true }
        });
        if let Some(ov) = state_overrides {
            cfg["stateOverrides"] = ov.clone();
        }
        reqs.push((
            "debug_traceCallMany",
            json!([
                [{ "transactions": [victim_call, arb_call] }],
                { "blockNumber": block_hex },
                cfg
            ]),
        ));
    }
    for (call, overrides) in extra_calls {
        let mut cfg = json!({
            "tracer": "prestateTracer",
            "tracerConfig": { "disableCode": true }
        });
        if let Some(ov) = overrides {
            cfg["stateOverrides"] = ov.clone();
        }
        reqs.push(("debug_traceCall", json!([call, block_hex, cfg])));
    }

    let resps = rpc.batch(reqs);
    let mut patch = PrestatePatch::default();
    let mut any_bundle_ok = false;

    for resp in resps.iter().take(arb_calls.len()).flatten() {
        if patch.merge_trace_call_many_bundle(resp, skip_override_addr) {
            any_bundle_ok = true;
        }
    }

    if !any_bundle_ok {
        // RPC rejected debug_traceCallMany: fall back gracefully to standalone debug_traceCall.
        let mut fallback_calls: Vec<(Value, Option<Value>)> =
            Vec::with_capacity(arb_calls.len() + extra_calls.len());
        for arb_call in arb_calls {
            fallback_calls.push((arb_call.clone(), state_overrides.cloned()));
        }
        fallback_calls.extend(extra_calls.iter().cloned());
        return prefetch_prestate_calls(rpc, block, &fallback_calls, skip_override_addr, code_cache, db);
    }

    for map in resps.into_iter().skip(arb_calls.len()).flatten().filter_map(|v| match v {
        Value::Object(m) => Some(m),
        _ => None,
    }) {
        patch.merge_head_map(&map, skip_override_addr, false);
    }

    apply_patch_to_db(rpc, &block_hex, patch, code_cache, db, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_prestate_preserves_head_values_and_seeds_arb_only_slots() {
        let pool = Address::repeat_byte(0x11);
        let other_pool = Address::repeat_byte(0x22);
        let searcher = Address::repeat_byte(0x33);

        let slot_mutated = B256::repeat_byte(0x01);
        let slot_arb_only = B256::repeat_byte(0x02);
        let head_val = B256::repeat_byte(0xaa);
        let post_victim_val = B256::repeat_byte(0xbb);
        let arb_only_val = B256::repeat_byte(0xcc);

        let trace_resp = json!([[
            {
                format!("{pool:#x}"): {
                    "balance": "0x10",
                    "nonce": 1,
                    "storage": {
                        format!("{slot_mutated:#x}"): format!("{head_val:#x}")
                    }
                }
            },
            {
                format!("{pool:#x}"): {
                    "balance": "0x999",
                    "nonce": 2,
                    "storage": {
                        format!("{slot_mutated:#x}"): format!("{post_victim_val:#x}"),
                        format!("{slot_arb_only:#x}"): format!("{arb_only_val:#x}")
                    }
                },
                format!("{other_pool:#x}"): {
                    "balance": "0x55",
                    "nonce": 3,
                    "storage": {
                        format!("{slot_arb_only:#x}"): format!("{arb_only_val:#x}")
                    }
                },
                format!("{searcher:#x}"): {
                    "balance": "0xde0b6b3a7640000",
                    "nonce": 7
                }
            }
        ]]);

        let mut patch = PrestatePatch::default();
        assert!(patch.merge_trace_call_many_bundle(&trace_resp, Some(searcher)));

        // Searcher override account must be skipped.
        assert!(!patch.accounts.contains_key(&searcher));
        // Pool touched by victim MUST retain exact head balance/nonce (0x10, 1), NOT post-victim (0x999, 2).
        assert_eq!(patch.accounts.get(&pool), Some(&(U256::from(0x10u64), 1)));
        // Other pool untouched by victim gets its head balance/nonce.
        assert_eq!(patch.accounts.get(&other_pool), Some(&(U256::from(0x55u64), 3)));

        let slot_map: std::collections::HashMap<(Address, Word), Word> =
            patch.slots.into_iter().map(|(a, k, v)| ((a, k), v)).collect();
        // Victim-mutated slot MUST retain exact head value (0xaa), never post-victim (0xbb).
        assert_eq!(slot_map.get(&(pool, slot_mutated.into())), Some(&head_val.into()));
        // Post-victim arb-only slot on the SAME pool IS seeded with its exact head value (0xcc).
        assert_eq!(slot_map.get(&(pool, slot_arb_only.into())), Some(&arb_only_val.into()));
        assert_eq!(slot_map.get(&(other_pool, slot_arb_only.into())), Some(&arb_only_val.into()));
    }

    #[test]
    #[ignore]
    fn live_debug_trace_call_many_latency() {
        let rpc_url = std::env::var("MEV_RPC").unwrap_or_else(|_| "http://127.0.0.1:8545".to_string());
        let rpc = crate::state::discovery::ChainRpc::connect(&rpc_url)
            .expect("connect rpc");
        let head = rpc.head().expect("head");
        let weth: Address = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2".parse().unwrap();
        let caller: Address = "0x0000000000000000000000000000000000001234".parse().unwrap();
        let victim_call = json!({
            "from": format!("{caller:#x}"),
            "to": format!("{weth:#x}"),
            "value": "0x1",
            "data": "0xd0e30db0"
        });
        let bal_cd = format!("0x70a08231000000000000000000000000{:x}", caller);
        let arb_calls = vec![json!({
            "from": format!("{caller:#x}"),
            "to": format!("{weth:#x}"),
            "data": bal_cd
        })];
        let overrides = json!({
            format!("{caller:#x}"): { "balance": "0xde0b6b3a7640000" }
        });
        let mut code_cache = AddressMap::default();
        let mut latencies_ms = Vec::new();
        for _ in 0..3 {
            let db = crate::fork::BlockchainDb::new(crate::fork::BlockchainDbMeta::default(), None);
            let t0 = std::time::Instant::now();
            let stats = prefetch_prestate_bundle(
                &rpc, head, &victim_call, &arb_calls, Some(&overrides), &[], Some(caller), &mut code_cache, &db,
            );
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            latencies_ms.push(ms);
            assert!(stats.used_trace_call_many, "expected debug_traceCallMany to succeed on node1");
            assert!(stats.slots_seeded >= 1, "expected WETH balance slot seeded");
        }
        eprintln!("TRACE_CALL_MANY_LIVE: head={head} latencies_ms={latencies_ms:?}");
    }
}

