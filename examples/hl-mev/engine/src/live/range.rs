//! Compact block-consistent pool reads. A V3 spot quote is valid only to
//! the next liquidity change; do not project it across empty tick ranges.
use super::discovery::{Call3, Result3};
use crate::{
    graph::PoolGraph,
    types::{PoolData, PoolId},
    venues::univ3::u256_to_f64,
};
use alloy_primitives::{Address, Bytes, U256, address};
use alloy_sol_types::{SolCall, sol};
pub const ADDRESS: Address = address!("000000000000000000000000000000000000f1b0");
pub const CODE: &str = include_str!("../../../contracts/out/RangeLens.hex");
pub const ROW: usize = 96;
sol! {function sample(bytes pools) external view returns(bytes data);}

pub fn encode(g: &PoolGraph) -> Call3 {
    let mut records = Vec::with_capacity(g.pool_count * 23);
    for p in g.pools[..g.pool_count].iter().flatten() {
        let (kind, spacing) = match &p.data {
            PoolData::UniV3(s) => (1, s.tick_spacing),
            PoolData::AlgebraV3(s) => (2, s.v3.tick_spacing),
            _ => continue,
        };
        records.extend_from_slice(p.address.as_slice());
        records.extend_from_slice(&u16::try_from(spacing).unwrap_or(0).to_be_bytes());
        records.push(kind);
    }
    Call3 { target: ADDRESS, allowFailure: true, callData: sampleCall { pools: records.into() }.abi_encode().into() }
}

pub fn decode(r: &Result3) -> Result<Bytes, String> {
    if !r.success {
        return Err("range lens reverted".into());
    }
    sampleCall::abi_decode_returns(&r.returnData).map_err(|e| e.to_string())
}

/// First initialized tick on each side in the returned word. If there is
/// none, the edge of the *known word* is the conservative stopping point.
/// For other tick layouts we have only the two adjacent grid lines.
fn boundaries(tick: i32, spacing: i32, word: Option<U256>) -> (i32, i32) {
    let compressed = tick.div_euclid(spacing);
    let Some(bits) = word else {
        return (compressed * spacing, (compressed + 1) * spacing);
    };
    let offset = compressed.rem_euclid(256) as usize;
    let first = compressed - offset as i32;
    let lower_bits = bits & (U256::MAX >> (255 - offset));
    let upper_bits = if offset == 255 { U256::ZERO } else { bits >> (offset + 1) };
    let low = first + lower_bits.bit_len().saturating_sub(1) as i32;
    let high = if upper_bits.is_zero() { first + 256 } else { compressed + 1 + upper_bits.trailing_zeros() as i32 };
    (low.saturating_mul(spacing).max(-887272), high.saturating_mul(spacing).min(887272))
}

pub fn apply(g: &mut PoolGraph, i: usize, buf: &[u8]) -> Option<(bool, bool)> {
    let pack = U256::from_be_slice(&buf[..32]);
    let sqrt = pack & ((U256::from(1) << 160usize) - U256::from(1));
    let tick = ((pack.as_limbs()[2] >> 32) as i32) << 8 >> 8;
    let fee = ((pack >> 184usize).as_limbs()[0] & 0xff_ffff) as u32;
    let liq: u128 = U256::from_be_slice(&buf[32..64]).try_into().ok()?;
    if tick.abs() > 887272 || sqrt.is_zero() || fee >= 1_000_000 || liq == 0 {
        return None;
    }
    let state = match &mut g.pool_mut(PoolId(i as u16)).data {
        PoolData::UniV3(s) => s,
        PoolData::AlgebraV3(s) => {
            s.dynamic_fee_ppm = fee;
            &mut s.v3
        }
        _ => return None,
    };
    state.tick = tick;
    state.liquidity = liq;
    state.sqrt_price_x96 = sqrt;
    state.fee_ppm = fee;
    let spacing = state.tick_spacing;
    let limits = if spacing > 0 && spacing <= u16::MAX as i32 {
        let word = pack.bit(208).then(|| U256::from_be_slice(&buf[64..96]));
        let (low, high) = boundaries(tick, spacing, word);
        let p = u256_to_f64(sqrt) / (1u128 << 96) as f64;
        let l = liq as f64 * 0.99999 / (1.0 - fee as f64 / 1e6);
        let p0 = 1.0001_f64.powf(low as f64 / 2.0);
        let p1 = 1.0001_f64.powf(high as f64 / 2.0);
        [(l * (1. / p0 - 1. / p)).max(0.), (l * (p1 - p)).max(0.)]
    } else {
        // V3 ABI on oracle pools that have no tick grid.
        [f64::INFINITY; 2]
    };
    g.edges[2 * i].input_limit = limits[0];
    g.edges[2 * i + 1].input_limit = limits[1];
    Some((limits[0] > 0.0, limits[1] > 0.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn boundaries_respect_negative_ticks_and_never_cross_unknown_words() {
        let one = U256::from(1);
        let w = (one << 252usize) | (one << 255usize);
        assert_eq!(boundaries(-21, 10, Some(w)), (-40, -10));
        assert_eq!(boundaries(-1, 10, Some(w)), (-10, 0));
        assert_eq!(boundaries(-1, 10, None), (-10, 0));
        assert_eq!(boundaries(2560, 10, Some(U256::ZERO)), (2560, 5120));
        assert_eq!(boundaries(10, 10, Some((one << 1usize) | (one << 2usize))), (10, 20));
    }
    #[test]
    fn compact_rows_validate_signed_tick_and_directional_room() {
        use crate::{limits::addrs, types::*};
        let mut g = PoolGraph::new_boxed();
        let a = g.add_token(addrs::WHYPE, 18, b"W");
        let b = g.add_token(addrs::USDC, 6, b"U");
        g.add_pool(PoolEntry {
            address: Address::with_last_byte(3),
            token0: a,
            token1: b,
            data: PoolData::UniV3(UniV3State { tick_spacing: 10, ..Default::default() }),
        });
        let sqrt = U256::from((1.0001f64.powf(-1.25) * (1u128 << 96) as f64) as u128);
        let mut r = [0u8; 96];
        let pack = sqrt | (U256::from(0xfffffdu64) << 160usize) | (U256::from(500) << 184usize);
        r[..32].copy_from_slice(&pack.to_be_bytes::<32>());
        r[32..64].copy_from_slice(&U256::from(1_000_000_000u64).to_be_bytes::<32>());
        assert_eq!(apply(&mut g, 0, &r), Some((true, true)));
        assert!(matches!(g.pool(PoolId(0)).data,PoolData::UniV3(s) if s.tick== -3 && s.fee_ppm==500));
        assert!(g.edges[0].input_limit > g.edges[1].input_limit && g.edges[0].input_limit < 500_000.);
        assert!(apply(&mut g, 0, &[0; 96]).is_none());
    }
}
