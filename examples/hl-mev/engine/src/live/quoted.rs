//! Read quote curves in the same state as the AMMs. WooPP is one contract
//! across many pairs, never independent liquidity within a single path.
use super::discovery::{Call3, Result3};
use crate::graph::PoolGraph;
use crate::limits::addrs::{UBTC, UETH, USDC, USDT0, WHYPE};
use crate::types::{PoolData, PoolEntry};
use crate::venues::oracle::{HYPE_USDC, HYPE_USDT, LEVELS, Ladder, QuotedPool, WOO, WOO_LEVELS};
use alloy_primitives::{Address, U256};
use alloy_sol_types::{SolCall, sol};

sol! {
    function quoteLadder(address token, uint256[] amounts) external view returns(uint256[] outputs,uint256[] fees,uint256 status);
    function query(address tokenIn, address tokenOut, uint256 amount) external view returns(uint256);
}

const MARKETS: &[(Address, Address, Address)] = &[
    (HYPE_USDC, WHYPE, USDC),
    (HYPE_USDT, WHYPE, USDT0),
    (WOO, WHYPE, USDC),
    (WOO, WHYPE, USDT0),
    (WOO, WHYPE, UBTC),
    (WOO, WHYPE, UETH),
    (WOO, UBTC, USDC),
    (WOO, UETH, USDC),
    (WOO, USDC, USDT0),
];

pub fn add_markets(g: &mut PoolGraph) -> Result<(), String> {
    for &(address, a, b) in MARKETS {
        let token0 = g.find_token(a).ok_or("missing oracle input")?;
        let token1 = g.find_token(b).ok_or("missing oracle output")?;
        g.add_pool(PoolEntry { address, token0, token1, data: PoolData::Quoted(QuotedPool::default()) });
    }
    Ok(())
}

fn side(token: Address, woo: bool) -> Ladder {
    // Fixed raw quantities per asset; currency conversions use ONLY the
    // returned amounts, never a reference price or a decimal assumption.
    let unit = match token {
        WHYPE => 100_000_000_000_000_000u128,
        USDC | USDT0 => 5_000_000,
        UBTC => 10_000,
        UETH => 3_000_000_000_000_000,
        _ => return Ladder::default(),
    };
    let mults = if woo { [1, 5, 20, 100, 500, 2000, 0, 0, 0, 0] } else { [1, 3, 10, 30, 60, 120, 240, 500, 1000, 2000] };
    Ladder { inputs: mults.map(|m| unit * m), ..Default::default() }
}

pub fn calls(batch: &mut Vec<Call3>, target: Address, a: Address, b: Address) {
    for (token_in, token_out) in [(a, b), (b, a)] {
        let ladder = side(token_in, target == WOO);
        if target == WOO {
            for q in &ladder.inputs[..WOO_LEVELS] {
                let cd = queryCall { tokenIn: token_in, tokenOut: token_out, amount: U256::from(*q) }.abi_encode();
                batch.push(Call3 { target, allowFailure: true, callData: cd.into() });
            }
        } else {
            let cd = quoteLadderCall { token: token_in, amounts: ladder.inputs.map(U256::from).to_vec() }.abi_encode();
            batch.push(Call3 { target, allowFailure: true, callData: cd.into() });
        }
    }
}

pub const fn width(woo: bool) -> usize {
    if woo { 2 * WOO_LEVELS } else { 2 }
}

fn decode(token: Address, woo: bool, rows: &[Result3]) -> Ladder {
    let mut ladder = side(token, woo);
    if woo {
        for (out, r) in ladder.outputs.iter_mut().zip(rows) {
            if !r.success || r.returnData.len() != 32 {
                break;
            }
            *out = u128::try_from(U256::from_be_slice(&r.returnData)).unwrap_or(0);
            if *out == 0 {
                break;
            }
        }
    } else if rows[0].success
        && let Ok(d) = quoteLadderCall::abi_decode_returns(&rows[0].returnData)
    {
        // Some venues return a successful prefix and a zero suffix after
        // the first exhausted level. Never interpolate across the gap.
        if d.outputs.len() == LEVELS && d.fees.len() == LEVELS && (d.status.is_zero() || d.status == U256::from(3)) {
            for (out, q) in ladder.outputs.iter_mut().zip(d.outputs) {
                *out = q.try_into().unwrap_or(0);
                if *out == 0 {
                    break;
                }
            }
        }
    }
    ladder
}

pub fn refresh(g: &mut PoolGraph, idx: usize, r: &[Result3]) -> (bool, bool) {
    let p = g.pools[idx].as_mut().expect("discovered pool");
    let woo = p.address == WOO;
    let a = g.tokens[p.token0.0 as usize].address;
    let b = g.tokens[p.token1.0 as usize].address;
    let (l, r) = r.split_at(width(woo) / 2);
    let forward = decode(a, woo, l);
    let reverse = decode(b, woo, r);
    p.data = PoolData::Quoted(QuotedPool { forward, reverse });
    (forward.outputs[0] != 0, reverse.outputs[0] != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_direction_and_exhausted_woo_prefix() {
        let mut g = PoolGraph::new_boxed();
        for (_, a, d) in super::super::discovery::CORE_FLASH_TOKENS {
            g.add_token(*a, *d, b"");
        }
        add_markets(&mut g).unwrap();
        let rows: Vec<_> = (0..width(true))
            .map(|i| Result3 { success: i != 1 && i != WOO_LEVELS, returnData: U256::from(1234).to_be_bytes::<32>().to_vec().into() })
            .collect();
        assert_eq!(refresh(&mut g, 2, &rows), (true, false));
        let PoolData::Quoted(s) = g.pools[2].as_ref().unwrap().data else { panic!() };
        assert_eq!(s.forward.outputs[0], 1234);
        assert!(s.forward.outputs[1..].iter().all(|&v| v == 0));
        assert_eq!(s.reverse.rate(), 0.0);
    }
}
