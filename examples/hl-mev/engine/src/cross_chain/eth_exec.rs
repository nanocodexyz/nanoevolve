//! Ethereum Mainnet QuoterV2 multi-tick verification + SwapRouter02 EIP-1559 execution leg
//! (both direct single-hop and multi-hop `token -> WETH -> USDC` routing)
//! for the HyperCore <-> Ethereum cross-chain CEX-DEX engine.

use super::quote::Request;
use alloy_consensus::{SignableTransaction, TxEip1559};
use alloy_primitives::{Address, Bytes, TxKind, U256, address};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::{SolCall, sol};

pub const ETH_CHAIN_ID: u64 = 1;
pub const UNIV3_QUOTER_V2: Address = address!("0x61fFE014bA17989E743c5F6cB21bF9697530B21e");
pub const UNIV3_SWAP_ROUTER_02: Address = address!("0x68b3465833fb72A70ecDF485E0e4C7bD8665Fc45");
pub const FLASHBOTS_PROTECT_RPC: &str = "https://rpc.flashbots.net/fast";
pub const ETH_WETH: Address = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
pub const ETH_USDC: Address = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
pub const ETH_USDT: Address = address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");

sol! {
    struct QuoteExactInputSingleParams {
        address tokenIn;
        address tokenOut;
        uint256 amountIn;
        uint24 fee;
        uint160 sqrtPriceLimitX96;
    }
    function quoteExactInputSingle(QuoteExactInputSingleParams params) external returns (
        uint256 amountOut,
        uint160 sqrtPriceX96After,
        uint32 initializedTicksCrossed,
        uint256 gasEstimate
    );
    struct ExactInputSingleParams {
        address tokenIn;
        address tokenOut;
        uint24 fee;
        address recipient;
        uint256 amountIn;
        uint256 amountOutMinimum;
        uint160 sqrtPriceLimitX96;
    }
    function exactInputSingle(ExactInputSingleParams params) external payable returns (uint256 amountOut);

    struct ExactOutputSingleParams {
        address tokenIn;
        address tokenOut;
        uint24 fee;
        address recipient;
        uint256 amountOut;
        uint256 amountInMaximum;
        uint160 sqrtPriceLimitX96;
    }
    function exactOutputSingle(ExactOutputSingleParams params) external payable returns (uint256 amountIn);

    struct ExactInputParams {
        bytes path;
        address recipient;
        uint256 amountIn;
        uint256 amountOutMinimum;
    }
    function exactInput(ExactInputParams params) external payable returns (uint256 amountOut);

    struct ExactOutputParams {
        bytes path;
        address recipient;
        uint256 amountOut;
        uint256 amountInMaximum;
    }
    function exactOutput(ExactOutputParams params) external payable returns (uint256 amountIn);
}

#[derive(Clone, Copy, Debug)]
pub struct VerifiedEthQuote {
    pub amount_out_raw: U256,
    pub ticks_crossed: u32,
    pub gas_estimate: u64,
}

/// Map a cross-chain asset symbol to its verified Ethereum Mainnet ERC-20 address.
pub fn eth_token_address(symbol: &str) -> Option<Address> {
    Some(match symbol {
        "ETH" => ETH_WETH,
        "BTC" => address!("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599"),
        "AAVE" => address!("0x7Fc66500c84A76Ad7e9c93437bFc5Ac33E2DDaE9"),
        "UNI" => address!("0x1f9840a85d5aF5bf1D1762F925BDADdC4201F984"),
        "LINK" => address!("0x514910771AF9Ca656af840dff83E8264EcF986CA"),
        "ENA" => address!("0x57e114B691Db790C35207b2e685D4A43181e6061"),
        "LDO" => address!("0x5A98FcBEA516Cf06857215779Fd812CA3beF1B32"),
        "PENDLE" => address!("0x808507121B80c02388fAd14726482e061B8da827"),
        "CRV" => address!("0xD533a949740bb3306d119CC777fa900bA034cd52"),
        "ONDO" => address!("0xfAbA6f8e4a5E8Ab82F62fe7C39859FA577269BE3"),
        "ENS" => address!("0xC18360217D8F7Ab5e7c516566761Ea12Ce7F9D72"),
        "COMP" => address!("0xc00e94Cb662C3520282E6f5717214004A7f26888"),
        "SNX" => address!("0xC011a73ee8576Fb46F5E1c5751cA3B9Fe0af2a6F"),
        "MKR" => address!("0x9f8F72aA9304c8B593d555F12eF6589cC3A579A2"),
        "MORPHO" => address!("0x58D97B57BB95320F9a05dC918Aef65434969c2B2"),
        "EIGEN" => address!("0xec53bF9167f50cDEB3Ae105f56099aaaB9061F83"),
        "SPX" => address!("0xE0f63A424a4439cBE457D80E4f4b51aD25b2c56C"),
        "SYRUP" => address!("0x643C4E15d7d62Ad0aBeC4a9BD4b001aA3Ef52d66"),
        "PAXG" => address!("0x45804880De22913dAFE09f4980848ECE6EcbAf78"),
        "ARB" => address!("0xB50721BCf8d664c30412Cfbc6cf7a15145234ad1"),
        _ => return None,
    })
}

/// Execute an exact on-chain multi-tick UniV3 quote via QuoterV2.quoteExactInputSingle().
pub async fn quote_eth_univ3_exact(
    client: &reqwest::Client,
    eth_rpc: &str,
    token_in: Address,
    token_out: Address,
    fee_ppm: u32,
    amount_in: U256,
) -> Result<VerifiedEthQuote, String> {
    let cd = quoteExactInputSingleCall {
        params: QuoteExactInputSingleParams {
            tokenIn: token_in,
            tokenOut: token_out,
            amountIn: amount_in,
            fee: alloy_primitives::aliases::U24::from(fee_ppm),
            sqrtPriceLimitX96: alloy_primitives::aliases::U160::ZERO,
        },
    }
    .abi_encode();
    let body = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "eth_call",
        "params": [{"to": format!("{UNIV3_QUOTER_V2:#x}"), "data": format!("0x{}", alloy_primitives::hex::encode(&cd))}, "latest"]
    });
    let resp = client.post(eth_rpc).json(&body).send().await.map_err(|e| format!("quoter net: {e}"))?;
    let val: serde_json::Value = resp.json().await.map_err(|e| format!("quoter json: {e}"))?;
    if let Some(err) = val.get("error") {
        return Err(format!("quoter revert: {err}"));
    }
    let hex = val.get("result").and_then(|v| v.as_str()).ok_or("quoter: missing result")?;
    let raw = alloy_primitives::hex::decode(hex.trim_start_matches("0x")).map_err(|e| format!("quoter hex: {e}"))?;
    if raw.len() < 128 {
        return Err("quoter: short return".into());
    }
    Ok(VerifiedEthQuote {
        amount_out_raw: U256::from_be_slice(&raw[0..32]),
        ticks_crossed: U256::from_be_slice(&raw[64..96]).to::<u32>(),
        gas_estimate: U256::from_be_slice(&raw[96..128]).to::<u64>(),
    })
}

/// Encode a Uniswap V3 packed multi-hop path: `[token0(20B)][fee0(3B)][token1(20B)]...`.
pub fn encode_multihop_path(tokens: &[Address], fees_ppm: &[u32]) -> Result<Bytes, String> {
    if tokens.len() < 2 || tokens.len() != fees_ppm.len() + 1 {
        return Err("invalid multihop path dimensions".into());
    }
    let mut path = Vec::with_capacity(tokens.len() * 20 + fees_ppm.len() * 3);
    for (i, tok) in tokens.iter().enumerate() {
        path.extend_from_slice(tok.as_slice());
        if let Some(&fee) = fees_ppm.get(i) {
            if fee > 0xFF_FFFF {
                return Err("fee exceeds uint24".into());
            }
            path.extend_from_slice(&fee.to_be_bytes()[1..]);
        }
    }
    Ok(Bytes::from(path))
}

/// Encode SwapRouter02.exactInputSingle() calldata with strict min-output slippage guard.
pub fn encode_swap_router_single(
    token_in: Address,
    token_out: Address,
    fee_ppm: u32,
    recipient: Address,
    amount_in: U256,
    amount_out_min: U256,
) -> Bytes {
    Bytes::from(
        exactInputSingleCall {
            params: ExactInputSingleParams {
                tokenIn: token_in,
                tokenOut: token_out,
                fee: alloy_primitives::aliases::U24::from(fee_ppm),
                recipient,
                amountIn: amount_in,
                amountOutMinimum: amount_out_min,
                sqrtPriceLimitX96: alloy_primitives::aliases::U160::ZERO,
            },
        }
        .abi_encode(),
    )
}

/// Encode SwapRouter02.exactOutputSingle() calldata with strict max-input slippage guard.
pub fn encode_swap_router_exact_output_single(
    token_in: Address,
    token_out: Address,
    fee_ppm: u32,
    recipient: Address,
    amount_out: U256,
    amount_in_max: U256,
) -> Bytes {
    Bytes::from(
        exactOutputSingleCall {
            params: ExactOutputSingleParams {
                tokenIn: token_in,
                tokenOut: token_out,
                fee: alloy_primitives::aliases::U24::from(fee_ppm),
                recipient,
                amountOut: amount_out,
                amountInMaximum: amount_in_max,
                sqrtPriceLimitX96: alloy_primitives::aliases::U160::ZERO,
            },
        }
        .abi_encode(),
    )
}

/// Encode SwapRouter02.exactInput() calldata for multi-hop paths (e.g. `token -> WETH -> USDC`).
pub fn encode_swap_router_exact_input(
    path: Bytes,
    recipient: Address,
    amount_in: U256,
    amount_out_min: U256,
) -> Bytes {
    Bytes::from(
        exactInputCall {
            params: ExactInputParams {
                path,
                recipient,
                amountIn: amount_in,
                amountOutMinimum: amount_out_min,
            },
        }
        .abi_encode(),
    )
}

/// Encode SwapRouter02.exactOutput() calldata for multi-hop paths.
/// Note: Uniswap V3 `exactOutput` expects `path` encoded in REVERSE (`tokenOut -> ... -> tokenIn`),
/// which matches `Request::path` directly (`base -> WETH -> stable`).
pub fn encode_swap_router_exact_output(
    path: Bytes,
    recipient: Address,
    amount_out: U256,
    amount_in_max: U256,
) -> Bytes {
    Bytes::from(
        exactOutputCall {
            params: ExactOutputParams {
                path,
                recipient,
                amountOut: amount_out,
                amountInMaximum: amount_in_max,
            },
        }
        .abi_encode(),
    )
}

/// Encode the exact SwapRouter02 calldata for a verified `quote::Request`, supporting both:
/// - Direct stable/base pools (`exactInputSingle` / `exactOutputSingle`)
/// - Multi-hop `token -> WETH -> USDC` pools (`exactInput` / `exactOutput`)
pub fn encode_swap_router_for_request(
    req: &Request,
    fee_ppm: u32,
    recipient: Address,
    quote_amount: U256,
) -> Bytes {
    if req.direct() {
        if req.sell_base() {
            encode_swap_router_single(req.base, req.stable, fee_ppm, recipient, req.units, quote_amount)
        } else {
            encode_swap_router_exact_output_single(req.stable, req.base, fee_ppm, recipient, req.units, quote_amount)
        }
    } else if req.sell_base() {
        // Forward multi-hop path: base -> WETH -> stable
        encode_swap_router_exact_input(req.path.clone(), recipient, req.units, quote_amount)
    } else {
        // Reverse multi-hop path required by exactOutput: base -> WETH -> stable (tokenOut -> WETH -> tokenIn)
        encode_swap_router_exact_output(req.path.clone(), recipient, req.units, quote_amount)
    }
}

/// Sign and send a private Ethereum Mainnet SwapRouter02 tx via Flashbots Protect after eth_call pre-check.
pub async fn submit_eth_swap_private(
    client: &reqwest::Client,
    read_rpc: &str,
    private_rpc: &str,
    signer: &PrivateKeySigner,
    calldata: Bytes,
    gas_limit: u64,
    preflight: &super::quote::Basis,
) -> Result<String, String> {
    let from = signer.address();
    use crate::{landing::settle::quantity, live::discovery::rpc_call};
    use serde_json::json;
    if private_rpc != FLASHBOTS_PROTECT_RPC {
        return Err("unrecognized private transport".into());
    }
    let call = json!({"from":from,"to":UNIV3_SWAP_ROUTER_02,"data":alloy_primitives::hex::encode_prefixed(&calldata),"gas":format!("0x{gas_limit:x}")});
    let (sim, chain, header, nonce, pending) = tokio::try_join!(
        rpc_call(client, read_rpc, "eth_call", json!([call, "latest"])),
        rpc_call(client, read_rpc, "eth_chainId", json!([])),
        rpc_call(client, read_rpc, "eth_getBlockByNumber", json!(["latest", false])),
        rpc_call(client, read_rpc, "eth_getTransactionCount", json!([from, "latest"])),
        rpc_call(client, read_rpc, "eth_getTransactionCount", json!([from, "pending"]))
    )?;
    let amount: U256 = serde_json::from_value(sim).map_err(|_| "invalid router result")?;
    if amount.is_zero()
        || quantity(&chain)? != ETH_CHAIN_ID
        || quantity(&header["number"])? != preflight.eth_block
        || super::quote::now_ms().checked_sub(preflight.book_ms).is_none_or(|age| age > super::types::STALE_QUOTE_MS)
    {
        return Err("stale or wrong-chain spot preflight".into());
    }
    let nonce = quantity(&nonce)?;
    if nonce != quantity(&pending)? {
        return Err("outstanding account nonce".into());
    }
    let base_gp = u128::from(quantity(&header["baseFeePerGas"])?);
    let priority_fee_wei = u128::from(super::quote::PRIORITY_WEI);
    let tx = TxEip1559 {
        chain_id: ETH_CHAIN_ID,
        nonce,
        gas_limit,
        max_fee_per_gas: base_gp + base_gp.div_ceil(8) + priority_fee_wei,
        max_priority_fee_per_gas: priority_fee_wei,
        to: TxKind::Call(UNIV3_SWAP_ROUTER_02),
        value: U256::ZERO,
        access_list: Default::default(),
        input: calldata,
    };
    let sig = signer.sign_hash_sync(&tx.signature_hash()).map_err(|e| format!("eth sign: {e}"))?;
    let signed = tx.into_signed(sig);
    let mut raw = Vec::with_capacity(signed.eip2718_encoded_length());
    signed.eip2718_encode(&mut raw);

    let send_v: serde_json::Value = client
        .post(private_rpc)
        .json(&serde_json::json!({"jsonrpc":"2.0","id":4,"method":"eth_sendRawTransaction","params":[format!("0x{}", alloy_primitives::hex::encode(&raw))]}))
        .send()
        .await
        .map_err(|e| format!("eth send net: {e}"))?
        .json()
        .await
        .map_err(|e| format!("eth send json: {e}"))?;
    if let Some(err) = send_v.get("error") {
        return Err(format!("eth send err: {err}"));
    }
    let hash = alloy_primitives::keccak256(&raw);
    if send_v["result"] != json!(hash) {
        return Err(format!("uncertain private submission {hash}"));
    }
    Ok(format!("{hash:#x}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cross_chain::{shadow::SHADOW_POOLS, types::*};

    #[test]
    fn swap_router_encoding_and_token_lookup() {
        assert_eq!(eth_token_address("ETH"), Some(ETH_WETH));
        assert_eq!(eth_token_address("PAXG"), Some(address!("0x45804880De22913dAFE09f4980848ECE6EcbAf78")));
        let cd = encode_swap_router_single(ETH_WETH, ETH_USDC, 500, Address::ZERO, U256::from(1_000_000_000_000_000_000u128), U256::from(1000u64));
        assert!(cd.len() > 200);
    }

    #[test]
    fn multihop_path_and_router_calldata_roundtrip() {
        let aave = eth_token_address("AAVE").unwrap();
        let path = encode_multihop_path(&[aave, ETH_WETH, ETH_USDC], &[500, 100]).unwrap();
        assert_eq!(path.len(), 66);
        assert_eq!(&path[0..20], aave.as_slice());
        assert_eq!(&path[23..43], ETH_WETH.as_slice());
        assert_eq!(&path[46..66], ETH_USDC.as_slice());

        let sell_plan = CrossPlan { direction: CrossDirection::SellEthBuyHl, optimal_size_base: 2.5, ..Default::default() };
        let sell_req = Request::new(&SHADOW_POOLS[7], &sell_plan, 2).unwrap();
        assert!(!sell_req.direct(), "AAVE-WETH pool must build a 2-hop WETH->USDC path");
        let sell_cd = encode_swap_router_for_request(&sell_req, 500, Address::with_last_byte(9), U256::from(750_000_000u64));
        let dec_in = exactInputCall::abi_decode(&sell_cd).expect("exactInput decode");
        assert_eq!(dec_in.params.path, sell_req.path);
        assert_eq!(dec_in.params.amountIn, sell_req.units);
        assert_eq!(dec_in.params.amountOutMinimum, U256::from(750_000_000u64));

        let buy_plan = CrossPlan { direction: CrossDirection::BuyEthSellHl, optimal_size_base: 2.5, ..Default::default() };
        let buy_req = Request::new(&SHADOW_POOLS[7], &buy_plan, 2).unwrap();
        let buy_cd = encode_swap_router_for_request(&buy_req, 500, Address::with_last_byte(9), U256::from(760_000_000u64));
        let dec_out = exactOutputCall::abi_decode(&buy_cd).expect("exactOutput decode");
        assert_eq!(dec_out.params.path, buy_req.path);
        assert_eq!(dec_out.params.amountOut, buy_req.units);
        assert_eq!(dec_out.params.amountInMaximum, U256::from(760_000_000u64));

        // Direct pool still routes through exactInputSingle / exactOutputSingle
        let direct_buy = Request::new(&SHADOW_POOLS[1], &buy_plan, 4).unwrap();
        assert!(direct_buy.direct());
        let direct_cd = encode_swap_router_for_request(&direct_buy, 500, Address::with_last_byte(9), U256::from(8_500_000_000u64));
        let dec_s = exactOutputSingleCall::abi_decode(&direct_cd).expect("exactOutputSingle decode");
        assert_eq!(dec_s.params.tokenIn, direct_buy.stable);
        assert_eq!(dec_s.params.tokenOut, direct_buy.base);
        assert_eq!(dec_s.params.amountOut, direct_buy.units);
    }
}
