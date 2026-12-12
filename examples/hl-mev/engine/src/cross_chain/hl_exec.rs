//! Authenticated HyperCore L1 Exchange client (https://api.hyperliquid.xyz/exchange)
//! implementing HyperLiquid official EIP-712 Phantom Agent signing + zero-dep canonical MsgPack.

use alloy_primitives::{Address, B256, keccak256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::{SolStruct, eip712_domain, sol};

pub const HL_EXCHANGE_URL: &str = "https://api.hyperliquid.xyz/exchange";
pub const HL_INFO_URL: &str = "https://api.hyperliquid.xyz/info";

sol! {
    struct Agent {
        string source;
        bytes32 connectionId;
    }
}

#[derive(Clone, Debug)]
pub struct HlOrderSpec {
    pub asset_idx: u32,
    pub is_buy: bool,
    pub limit_px: String,
    pub sz: String,
    pub reduce_only: bool,
    pub tif: String,
}

#[derive(Clone, Debug, Default)]
pub struct HlAccountState {
    pub account_value_usd: f64,
    pub withdrawable_usd: f64,
    pub total_ntl_pos_usd: f64,
    pub open_positions: Vec<(String, f64, f64)>,
}

fn mp_fixmap(buf: &mut Vec<u8>, len: usize) { assert!(len < 16); buf.push(0x80 | (len as u8)); }
fn mp_fixarray(buf: &mut Vec<u8>, len: usize) { assert!(len < 16); buf.push(0x90 | (len as u8)); }
fn mp_str(buf: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    if b.len() < 32 { buf.push(0xa0 | (b.len() as u8)); }
    else if b.len() <= 255 { buf.push(0xd9); buf.push(b.len() as u8); }
    else { buf.push(0xda); buf.extend_from_slice(&(b.len() as u16).to_be_bytes()); }
    buf.extend_from_slice(b);
}
fn mp_bool(buf: &mut Vec<u8>, v: bool) { buf.push(if v { 0xc3 } else { 0xc2 }); }
fn mp_uint(buf: &mut Vec<u8>, v: u64) {
    if v < 128 { buf.push(v as u8); }
    else if v <= u8::MAX as u64 { buf.push(0xcc); buf.push(v as u8); }
    else if v <= u16::MAX as u64 { buf.push(0xcd); buf.extend_from_slice(&(v as u16).to_be_bytes()); }
    else if v <= u32::MAX as u64 { buf.push(0xce); buf.extend_from_slice(&(v as u32).to_be_bytes()); }
    else { buf.push(0xcf); buf.extend_from_slice(&v.to_be_bytes()); }
}

pub fn normalize_wire_decimal(val: f64, decimals: usize) -> String {
    let s = format!("{val:.decimals$}");
    if s.contains('.') {
        let trimmed = s.trim_end_matches('0').trim_end_matches('.');
        if trimmed.is_empty() || trimmed == "-0" { "0".to_string() } else { trimmed.to_string() }
    } else { s }
}

pub fn encode_order_action_msgpack(orders: &[HlOrderSpec]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(128 * orders.len().max(1));
    mp_fixmap(&mut buf, 3);
    mp_str(&mut buf, "type"); mp_str(&mut buf, "order");
    mp_str(&mut buf, "orders"); mp_fixarray(&mut buf, orders.len());
    for o in orders {
        mp_fixmap(&mut buf, 6);
        mp_str(&mut buf, "a"); mp_uint(&mut buf, o.asset_idx as u64);
        mp_str(&mut buf, "b"); mp_bool(&mut buf, o.is_buy);
        mp_str(&mut buf, "p"); mp_str(&mut buf, &o.limit_px);
        mp_str(&mut buf, "s"); mp_str(&mut buf, &o.sz);
        mp_str(&mut buf, "r"); mp_bool(&mut buf, o.reduce_only);
        mp_str(&mut buf, "t"); mp_fixmap(&mut buf, 1); mp_str(&mut buf, "limit");
        mp_fixmap(&mut buf, 1); mp_str(&mut buf, "tif"); mp_str(&mut buf, &o.tif);
    }
    mp_str(&mut buf, "grouping"); mp_str(&mut buf, "na");
    buf
}

pub fn encode_cancel_action_msgpack(cancels: &[(u32, u64)]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(32 * cancels.len().max(1));
    mp_fixmap(&mut buf, 2);
    mp_str(&mut buf, "type"); mp_str(&mut buf, "cancel");
    mp_str(&mut buf, "cancels"); mp_fixarray(&mut buf, cancels.len());
    for &(asset_idx, oid) in cancels {
        mp_fixmap(&mut buf, 2);
        mp_str(&mut buf, "a"); mp_uint(&mut buf, asset_idx as u64);
        mp_str(&mut buf, "o"); mp_uint(&mut buf, oid);
    }
    buf
}

pub fn action_hash(action_msgpack: &[u8], nonce_ms: u64, vault: Option<Address>) -> B256 {
    let mut preimage = Vec::with_capacity(action_msgpack.len() + 30);
    preimage.extend_from_slice(action_msgpack);
    preimage.extend_from_slice(&nonce_ms.to_be_bytes());
    match vault {
        None => preimage.push(0x00),
        Some(addr) => { preimage.push(0x01); preimage.extend_from_slice(addr.as_slice()); }
    }
    keccak256(&preimage)
}

pub fn phantom_agent_signing_hash(conn_id: B256, is_mainnet: bool) -> B256 {
    let domain = eip712_domain! { name: "Exchange", version: "1", chain_id: 1337, verifying_contract: Address::ZERO, };
    let agent = Agent { source: if is_mainnet { "a".to_string() } else { "b".to_string() }, connectionId: conn_id };
    agent.eip712_signing_hash(&domain)
}

pub fn sign_l1_action(signer: &PrivateKeySigner, action_msgpack: &[u8], nonce_ms: u64, vault: Option<Address>, is_mainnet: bool) -> Result<serde_json::Value, String> {
    let conn_id = action_hash(action_msgpack, nonce_ms, vault);
    let digest = phantom_agent_signing_hash(conn_id, is_mainnet);
    let sig = signer.sign_hash_sync(&digest).map_err(|e| format!("hl sign: {e}"))?;
    let v = if sig.v() { 28u8 } else { 27u8 };
    Ok(serde_json::json!({ "r": format!("{:#066x}", sig.r()), "s": format!("{:#066x}", sig.s()), "v": v }))
}

pub async fn place_ioc_order(client: &reqwest::Client, signer: &PrivateKeySigner, order: &HlOrderSpec, nonce_ms: u64, is_mainnet: bool) -> Result<serde_json::Value, String> {
    let mp = encode_order_action_msgpack(std::slice::from_ref(order));
    let sig = sign_l1_action(signer, &mp, nonce_ms, None, is_mainnet)?;
    let action = serde_json::json!({
        "type": "order",
        "orders": [{ "a": order.asset_idx, "b": order.is_buy, "p": order.limit_px, "s": order.sz, "r": order.reduce_only, "t": { "limit": { "tif": order.tif } } }],
        "grouping": "na",
    });
    let payload = serde_json::json!({ "action": action, "nonce": nonce_ms, "signature": sig });
    let resp = client.post(HL_EXCHANGE_URL).json(&payload).send().await.map_err(|e| format!("hl order net: {e}"))?;
    resp.json().await.map_err(|e| format!("hl order json: {e}"))
}

pub async fn cancel_order(client: &reqwest::Client, signer: &PrivateKeySigner, asset_idx: u32, oid: u64, nonce_ms: u64, is_mainnet: bool) -> Result<serde_json::Value, String> {
    let mp = encode_cancel_action_msgpack(&[(asset_idx, oid)]);
    let sig = sign_l1_action(signer, &mp, nonce_ms, None, is_mainnet)?;
    let payload = serde_json::json!({ "action": { "type": "cancel", "cancels": [{ "a": asset_idx, "o": oid }] }, "nonce": nonce_ms, "signature": sig });
    let resp = client.post(HL_EXCHANGE_URL).json(&payload).send().await.map_err(|e| format!("hl cancel net: {e}"))?;
    resp.json().await.map_err(|e| format!("hl cancel json: {e}"))
}

pub async fn fetch_account_state(client: &reqwest::Client, user: Address) -> Result<HlAccountState, String> {
    let resp = client.post(HL_INFO_URL).json(&serde_json::json!({ "type": "clearinghouseState", "user": format!("{user:#x}") })).send().await.map_err(|e| format!("hl state net: {e}"))?;
    let v: serde_json::Value = resp.json().await.map_err(|e| format!("hl state json: {e}"))?;
    let ms = v.get("marginSummary");
    let parse_f = |k: &str| ms.and_then(|m| m.get(k)).and_then(|x| x.as_str()).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
    let mut open_positions = Vec::new();
    if let Some(arr) = v.get("assetPositions").and_then(|a| a.as_array()) {
        for ap in arr {
            if let Some(pos) = ap.get("position") {
                let coin = pos.get("coin").and_then(|c| c.as_str()).unwrap_or("").to_string();
                let szi = pos.get("szi").and_then(|x| x.as_str()).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                let epx = pos.get("entryPx").and_then(|x| x.as_str()).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                if szi.abs() > 0.0 { open_positions.push((coin, szi, epx)); }
            }
        }
    }
    Ok(HlAccountState {
        account_value_usd: parse_f("accountValue"),
        withdrawable_usd: v.get("withdrawable").and_then(|x| x.as_str()).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0),
        total_ntl_pos_usd: parse_f("totalNtlPos"),
        open_positions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{Signature, U256};
    #[test]
    fn msgpack_order_and_eip712_recovery_deterministic() {
        let signer: PrivateKeySigner = "0x0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".parse().unwrap();
        let order = HlOrderSpec { asset_idx: 1, is_buy: true, limit_px: "1450.5".into(), sz: "0.25".into(), reduce_only: false, tif: "Ioc".into() };
        let mp1 = encode_order_action_msgpack(std::slice::from_ref(&order));
        let mp2 = encode_order_action_msgpack(std::slice::from_ref(&order));
        assert_eq!(mp1, mp2);
        assert_eq!(mp1[0], 0x83, "3-key root fixmap");
        let nonce = 1_733_961_600_000u64;
        let sig_json = sign_l1_action(&signer, &mp1, nonce, None, true).expect("sign");
        let r: U256 = sig_json["r"].as_str().unwrap().parse().unwrap();
        let s: U256 = sig_json["s"].as_str().unwrap().parse().unwrap();
        let v = sig_json["v"].as_u64().unwrap() == 28;
        let sig = Signature::new(r, s, v);
        let digest = phantom_agent_signing_hash(action_hash(&mp1, nonce, None), true);
        let recovered = sig.recover_address_from_prehash(&digest).expect("recover");
        assert_eq!(recovered, signer.address(), "EIP-712 phantom agent must recover signer");
    }
    #[test]
    fn wire_decimal_normalization() {
        assert_eq!(normalize_wire_decimal(1450.5000, 4), "1450.5");
        assert_eq!(normalize_wire_decimal(100.000, 3), "100");
        assert_eq!(normalize_wire_decimal(0.0, 2), "0");
    }
}
