//! One eth_call, one state root. Header, trial executions and every mutable
//! field used by the planner are sampled together. HyperEVM's public endpoint
//! only serves "latest"; a numeric state tag would not pin a second RPC call.

use super::discovery::{
    Call3, MULTICALL3_ADDR, Result3, VOLATILE_FACTORY, aggregate3Call, feeCall, getFeeCall, getReservesCall, globalStateCall, liquidityCall, rpc_call,
    slot0Call,
};
use crate::{
    graph::PoolGraph,
    limits::{CHAIN_ID, MAX_EVM_VERIFY},
    types::{PoolData, PoolId},
};
use alloy_primitives::{Address, B256, Bytes, U256, address, hex};
use alloy_sol_types::{SolCall, sol};
use serde_json::json;

const PROBE: Address = address!("000000000000000000000000000000000000f1a4");
const PROBE_CODE: &str = include_str!("../../../contracts/out/FlashProbeHL.hex");

sol! {
    function getChainId() view returns(uint256);
    function getBlockNumber() view returns(uint256);
    function getBlockHash(uint256 number) view returns(bytes32);
    function getLastBlockHash() view returns(bytes32);
    function getCurrentBlockTimestamp() view returns(uint256);
    function getBasefee() view returns(uint256);
    struct Observation {
        bool success;
        uint256 gasSpent;
        uint256 delta;
        bytes4 reason;
    }
    function probe(bytes[] routes,uint256[] budgets) returns(Observation[]);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Stamp {
    pub block: u64,
    pub hash: B256,
    pub timestamp: u64,
    pub base_fee: u64,
}

pub struct Snapshot {
    pub stamp: Stamp,
    pub excluded: usize,
    pub trials: Vec<Observation>,
    pub signal_hash: Option<B256>,
}

fn add(target: Address, data: impl SolCall) -> Call3 {
    Call3 { target, allowFailure: true, callData: data.abi_encode().into() }
}

fn word(res: &Result3, i: usize) -> Option<U256> {
    if !res.success {
        return None;
    }
    Some(U256::from_be_slice(res.returnData.get(i * 32..(i + 1) * 32)?))
}

fn single(row: &Result3) -> Option<u64> {
    word(row, 0)?.try_into().ok()
}

fn stamp(h: &[Result3]) -> Option<Stamp> {
    if h.len() != 5 || single(&h[0])? != CHAIN_ID {
        return None;
    }
    // eth_call executes in the next block environment. The state being
    // observed is its parent (getLastBlockHash), not the pending block.
    let block = single(&h[1])?.checked_sub(1)?;
    let hash = B256::from(word(&h[2], 0)?.to_be_bytes::<32>());
    let timestamp = single(&h[3])?;
    let base_fee = single(&h[4])?;
    if hash == B256::ZERO || block == 0 || base_fee == 0 || timestamp == 0 {
        return None;
    }
    Some(Stamp { block, hash, timestamp, base_fee })
}

fn refresh_pool(pool: &mut PoolData, r: &[Result3]) -> Option<()> {
    let algebra = matches!(pool, PoolData::AlgebraV3(_));
    let state = match pool {
        PoolData::Solidly(s) if !s.stable => {
            let a: u128 = word(&r[0], 0)?.try_into().ok()?;
            let b: u128 = word(&r[0], 1)?.try_into().ok()?;
            let bps: u32 = word(&r[1], 0)?.try_into().ok()?;
            if a == 0 || b == 0 || bps >= 10_000 {
                return None;
            }
            s.reserve0 = a;
            s.reserve1 = b;
            s.fee_ppm = bps * 100;
            return Some(());
        }
        PoolData::UniV2(s) => {
            let a = word(&r[0], 0)?.try_into().ok()?;
            let b = word(&r[0], 1)?.try_into().ok()?;
            if a == 0 || b == 0 || a >= (1u128 << 112) || b >= (1u128 << 112) {
                return None;
            }
            s.reserve0 = a;
            s.reserve1 = b;
            return Some(());
        }
        PoolData::UniV3(s) => s,
        PoolData::AlgebraV3(s) => &mut s.v3,
        _ => return None,
    };
    let sqrt = word(&r[0], 0)?;
    let tick = word(&r[0], 1)?.as_limbs()[0] as i32;
    let liq: u128 = word(&r[1], 0)?.try_into().ok()?;
    // Algebra's globalState.lastFee need not match the fee for the next
    // trade. Read fee() on every sample, including V3-compatible forks.
    let fee: u32 = word(&r[2], 0)?.try_into().ok()?;
    if fee >= 1_000_000 || liq == 0 || sqrt.is_zero() || sqrt.bit_len() > 160 || !(-887272..=887272).contains(&tick) {
        return None;
    }
    state.sqrt_price_x96 = sqrt;
    state.tick = tick;
    state.liquidity = liq;
    state.fee_ppm = fee;
    if algebra && let PoolData::AlgebraV3(s) = pool {
        s.dynamic_fee_ppm = fee;
    }
    Some(())
}

/// Fixed discovery topology. A failed subcall deactivates both sides for
/// this snapshot. Never let a stale price survive a gap or a failed fetch.
pub struct Sampler {
    calls: Vec<Call3>,
    idle: String,
    compact: bool,
}

fn encode(calls: Vec<Call3>) -> String {
    hex::encode_prefixed(aggregate3Call { calls }.abi_encode())
}

impl Sampler {
    pub fn new(g: &PoolGraph) -> Result<Self, String> {
        let mut calls = vec![
            add(MULTICALL3_ADDR, getChainIdCall {}),
            add(MULTICALL3_ADDR, getBlockNumberCall {}),
            add(MULTICALL3_ADDR, getLastBlockHashCall {}),
            add(MULTICALL3_ADDR, getCurrentBlockTimestampCall {}),
            add(MULTICALL3_ADDR, getBasefeeCall {}),
        ];
        let compact = g.pool_count > 64;
        if compact {
            calls.push(super::range::encode(g));
        }
        for i in 0..g.pool_count {
            let p = g.pool(PoolId(i as u16));
            let a = p.address;
            match p.data {
                PoolData::Quoted(_) => super::quoted::calls(&mut calls, a, g.tokens[p.token0.0 as usize].address, g.tokens[p.token1.0 as usize].address),
                PoolData::Solidly(s) if !s.stable => {
                    calls.push(add(a, getReservesCall {}));
                    calls.push(add(VOLATILE_FACTORY, getFeeCall { pool: a, stable_: false }));
                }
                PoolData::UniV2(_) => calls.push(add(a, getReservesCall {})),
                PoolData::UniV3(_) | PoolData::AlgebraV3(_) if compact => {}
                PoolData::UniV3(_) | PoolData::AlgebraV3(_) => {
                    calls.push(if matches!(p.data, PoolData::UniV3(_)) { add(a, slot0Call {}) } else { add(a, globalStateCall {}) });
                    calls.push(add(a, liquidityCall {}));
                    calls.push(add(a, feeCall {}));
                }
                _ => return Err("unsupported snapshot venue".into()),
            };
        }
        Ok(Self { idle: encode(calls.clone()), calls, compact })
    }

    pub async fn read(&self, client: &reqwest::Client, rpc: &str, g: &mut PoolGraph, trials: &[(Bytes, u64)], signal_block: u64) -> Result<Snapshot, String> {
        if trials.len() > MAX_EVM_VERIFY {
            return Err("too many trials".into());
        }
        let encoded;
        let mut overrides = json!({});
        if self.compact {
            overrides[format!("{:#x}", super::range::ADDRESS)] = json!({"code":super::range::CODE.trim()});
        }
        let data = if trials.is_empty() {
            &self.idle
        } else {
            let mut batch = Vec::with_capacity(self.calls.len() + 2);
            // Probe FIRST so the state reads below cannot pre-warm the swap.
            batch.push(add(
                PROBE,
                probeCall { routes: trials.iter().map(|(cd, _)| cd.clone()).collect(), budgets: trials.iter().map(|(_, gas)| U256::from(*gas)).collect() },
            ));
            batch.push(add(MULTICALL3_ADDR, getBlockHashCall { number: U256::from(signal_block) }));
            batch.extend_from_slice(&self.calls);
            encoded = encode(batch);
            overrides[format!("{PROBE:#x}")] = json!({"code":PROBE_CODE.trim()});
            &encoded
        };
        // A zero-price eth_call makes BASEFEE return zero on this RPC. This
        // price is for simulation only and is NOT the bid of the proposed tx.
        let req = json!({"to":MULTICALL3_ADDR,"data":data,"gasPrice":"0x3b9aca00"});
        let result = rpc_call(client, rpc, "eth_call", json!([req, "latest", overrides])).await?;
        let raw = hex::decode(result.as_str().ok_or("snapshot missing response")?).map_err(|e| e.to_string())?;
        let out = aggregate3Call::abi_decode_returns(&raw).map_err(|e| e.to_string())?;
        self.apply(g, &out, trials.len())
    }

    fn apply(&self, g: &mut PoolGraph, out: &[Result3], n: usize) -> Result<Snapshot, String> {
        let skip = 2 * usize::from(n > 0);
        if out.len() != self.calls.len() + skip || g.edge_count != g.pool_count * 2 {
            return Err("incomplete snapshot".into());
        }
        let trials = if n == 0 {
            Vec::new()
        } else {
            if !out[0].success {
                return Err("probe reverted".into());
            }
            let obs = probeCall::abi_decode_returns(&out[0].returnData).map_err(|e| e.to_string())?;
            if obs.len() != n {
                return Err("incomplete trials".into());
            }
            obs
        };
        let rows = &out[skip..];
        let stamp = stamp(&rows[..5]).ok_or("invalid snapshot header")?;
        let mut excluded = 0;
        let mut j = 5;
        let packed = if self.compact {
            j += 1;
            super::range::decode(&rows[5])?
        } else {
            Bytes::new()
        };
        let mut cursor = 0;
        for i in 0..g.pool_count {
            let entry = g.pool(PoolId(i as u16));
            let quoted = matches!(entry.data, PoolData::Quoted(_));
            let width = match entry.data {
                PoolData::Quoted(_) => super::quoted::width(entry.address == crate::venues::oracle::WOO),
                PoolData::Solidly(_) => 2,
                PoolData::UniV2(_) => 1,
                _ if self.compact => 0,
                _ => 3,
            };
            let k = j + width;
            let chunk = rows.get(j..k).ok_or("snapshot topology")?;
            let (fwd, rev) = if width == 0 {
                let row = packed.get(cursor..cursor + super::range::ROW).ok_or("short range response")?;
                cursor += super::range::ROW;
                super::range::apply(g, i, row).unwrap_or((false, false))
            } else if quoted {
                super::quoted::refresh(g, i, chunk)
            } else {
                let ok = refresh_pool(&mut g.pool_mut(PoolId(i as u16)).data, chunk).is_some();
                (ok, ok)
            };
            if !fwd && !rev {
                excluded += 1;
            }
            g.edges[2 * i].active = fwd;
            g.edges[2 * i + 1].active = rev;
            j = k;
        }
        if j != rows.len() || cursor != packed.len() {
            return Err("snapshot topology changed".into());
        }
        g.state_version = stamp.block;
        let signal_hash = if n > 0 { word(&out[1], 0).map(|h| B256::from(h.to_be_bytes::<32>())) } else { None };
        Ok(Snapshot { stamp, excluded, trials, signal_hash })
    }
}

/// Probe up to `MAX_EVM_VERIFY` FlashArbHL calldatas against live "latest" state in ONE `eth_call`
/// via `FlashProbeHL` state override, returning exact verified `(success, gasSpent, delta, reason)`
/// for every route simultaneously with zero extra `eth_estimateGas` round-trips.
pub async fn probe_routes(
    client: &reqwest::Client,
    rpc: &str,
    trials: &[(Bytes, u64)],
) -> Result<Vec<Observation>, String> {
    if trials.is_empty() {
        return Ok(Vec::new());
    }
    if trials.len() > MAX_EVM_VERIFY {
        return Err("too many trials".into());
    }
    let calldata = probeCall {
        routes: trials.iter().map(|(cd, _)| cd.clone()).collect(),
        budgets: trials.iter().map(|(_, gas)| U256::from(*gas)).collect(),
    }
    .abi_encode();
    let req = json!({
        "to": format!("{PROBE:#x}"),
        "data": hex::encode_prefixed(&calldata),
        "gasPrice": "0x3b9aca00",
    });
    let overrides = json!({
        format!("{PROBE:#x}"): { "code": PROBE_CODE.trim() }
    });
    let result = rpc_call(client, rpc, "eth_call", json!([req, "latest", overrides])).await?;
    let raw = hex::decode(result.as_str().ok_or("probe missing response")?).map_err(|e| e.to_string())?;
    let obs = probeCall::abi_decode_returns(&raw).map_err(|e| e.to_string())?;
    if obs.len() != trials.len() {
        return Err("incomplete probe response".into());
    }
    Ok(obs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{limits::addrs, types::*};
    fn row(a: &[u64]) -> Result3 {
        Result3 { success: true, returnData: a.iter().flat_map(|&x| U256::from(x).to_be_bytes::<32>()).collect::<Vec<u8>>().into() }
    }
    #[test]
    fn volatile_pair_uses_factory_bps_and_fails_closed_on_missing_fee() {
        let mut pool = PoolData::Solidly(SolidlyState { stable: false, ..Default::default() });
        assert_eq!(refresh_pool(&mut pool, &[row(&[500, 900]), row(&[200])]), Some(()));
        assert!(matches!(pool,PoolData::Solidly(s) if s.fee_ppm==20_000));
        assert!(refresh_pool(&mut pool, &[row(&[500, 900]), row(&[])]).is_none());
    }
    #[test]
    fn missing_fee_or_liquidity_never_reuses_a_stale_pool() {
        let mut g = PoolGraph::new_boxed();
        let a = g.add_token(addrs::WHYPE, 18, b"W");
        let b = g.add_token(addrs::USDC, 6, b"U");
        g.add_pool(PoolEntry { address: Address::with_last_byte(90), token0: a, token1: b, data: PoolData::AlgebraV3(AlgebraV3State::default()) });
        let sampler = Sampler::new(&g).unwrap();
        let mut rows = vec![row(&[999]), row(&[11]), row(&[2]), row(&[3]), row(&[100_000_000]), row(&[42, 1, 500]), row(&[11]), row(&[306])];
        let s = sampler.apply(&mut g, &rows, 0).unwrap();
        assert_eq!(s.stamp.block, 10);
        assert_eq!(s.excluded, 0);
        assert!(matches!(g.pool(PoolId(0)).data,PoolData::AlgebraV3(v) if v.dynamic_fee_ppm==306 && v.v3.fee_ppm==306));
        for i in 5..8 {
            rows[i].success = false;
            assert_eq!(sampler.apply(&mut g, &rows, 0).unwrap().excluded, 1);
            assert!(!g.edges[0].active && !g.edges[1].active);
            rows[i].success = true;
        }
        rows[7] = row(&[800]);
        assert_eq!(sampler.apply(&mut g, &rows, 0).unwrap().excluded, 0);
        assert!(g.edges[0].active && g.edges[1].active);
        rows[0] = row(&[1]);
        assert!(sampler.apply(&mut g, &rows, 0).is_err());
        rows[0] = row(&[999]);
        rows[4] = row(&[0]);
        assert!(sampler.apply(&mut g, &rows, 0).is_err());
        assert!(sampler.apply(&mut g, &rows[..6], 0).is_err());
    }
}
