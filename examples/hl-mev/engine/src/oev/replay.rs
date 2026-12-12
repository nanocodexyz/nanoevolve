//! Local validation of the final loan on a detached archive state. A prestate
//! trace supplies bytecode and slots; the returned words must match eth_call.
use super::{
    BODY_GAS, PRICE_CAP, PROBE,
    archive::{Case, Rpc},
};
use alloy_consensus::{TxLegacy, transaction::Recovered};
use alloy_primitives::{Address, Bytes, TxKind, U256, hex};
use evm2::{
    BaseEvmTypes, Evm, ExecutionConfig, Precompiles, SpecId, Version,
    bytecode::Bytecode,
    env::BlockEnvExt,
    ethereum::{TxEnvelope, ethereum_tx_registry},
    evm::{AccountInfo, InMemoryDB},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Instant};

#[derive(Deserialize, Default)]
#[serde(default)]
struct Account {
    nonce: u64,
    balance: U256,
    code: Bytes,
    storage: BTreeMap<U256, U256>,
}

pub(super) async fn check(rpc: &Rpc<'_>, case: &Case, request: &Value, expected: &Bytes) -> Result<Value, String> {
    let raw = rpc
        .read(
            "debug_traceCall",
            json!([
                request,case.parent_tag(),{"tracer":"prestateTracer","timeout":"5s",
                    "stateOverrides":case.overrides(case.code()),"blockOverrides":case.block()}
            ]),
        )
        .await?;
    let accounts: BTreeMap<Address, Account> = serde_json::from_value(raw).map_err(|_| "invalid prestate trace")?;
    let count = accounts.len();
    let slots: usize = accounts.values().map(|a| a.storage.len()).sum();
    if count > 512 || slots > 32000 {
        return Err("oversized prestate".into());
    }
    let probe = accounts.get(&PROBE).ok_or("probe missing from prestate")?;
    if hex::encode_prefixed(&probe.code) != case.code().trim() || !probe.balance.is_zero() || probe.storage.values().any(|s| !s.is_zero()) {
        return Err("unexpected probe prestate".into());
    }
    let mut db = InMemoryDB::default();
    for (address, a) in accounts {
        let mut info = AccountInfo::default().with_balance(a.balance).with_nonce(a.nonce);
        if !a.code.is_empty() {
            info = info.with_code(Bytecode::new_legacy(a.code));
        }
        db.insert_account_info(&address, info);
        for (key, value) in a.storage {
            db.insert_account_storage(&address, &key, &value);
        }
    }
    let spec = SpecId::PRAGUE;
    let mut ver = Version::new(spec);
    ver.chain_id = 999;
    let config = ExecutionConfig::<BaseEvmTypes>::for_spec_and_version(spec, ver);
    let block =
        BlockEnvExt { number: U256::from(case.height), timestamp: U256::from(case.time), gas_limit: U256::from(super::GAS_LIMIT), ..Default::default() };
    let mut evm = Evm::new_with_execution_config(config, spec, block, ethereum_tx_registry(spec), db, Precompiles::base(spec));
    let input: Bytes = serde_json::from_value(request["data"].clone()).map_err(|_| "invalid local replay input")?;
    let tx = TxLegacy { chain_id: Some(999), nonce: 0, gas_price: PRICE_CAP, gas_limit: BODY_GAS, to: TxKind::Call(PROBE), value: U256::ZERO, input };
    let call = Recovered::new_unchecked(TxEnvelope::Legacy(tx), Address::ZERO);
    let mut us = [0u128; 31];
    let mut gas = 0;
    for t in &mut us {
        let start = Instant::now();
        let result = evm.transact(&call).map_err(|_| "invalid local call")?.discard();
        *t = start.elapsed().as_micros();
        if !result.status || &result.output != expected {
            return Err("local replay disagrees with RPC".into());
        }
        gas = result.tx_gas_used();
    }
    us.sort_unstable();
    Ok(json!({"matched":true,"accounts":count,"slots":slots,"samples":us.len(),"p50_us":us[15],"p95_us":us[29],"post_refund_gas":gas}))
}
