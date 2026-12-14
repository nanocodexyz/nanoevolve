//! Balancer V3 (Weighted & StableSwap) venue model for HyperEVM (chain 999).
//!
//! Direct Vault address: 0xbA1333333333a1BA1108E8412f11850A5C319bA9.
//! FlashArbHL / FlashLiquidatorHL packed step kind = 8 (BalancerV3).

use crate::venues::oracle::{LEVELS, Ladder, QuotedPool};
use crate::venues::univ3::{f64_to_u256, u256_to_f64};
use alloy_primitives::{Address, U256, address};
use alloy_sol_types::sol;

/// Canonical Balancer V3 Vault address (deterministic CREATE2 across EVM chains including chain 999).
pub const BALANCER_V3_VAULT: Address = address!("0xbA1333333333a1BA1108E8412f11850A5C319bA9");

/// Balancer V3 Vault Swap event topic0:
/// keccak256("Swap(address,address,address,uint256,uint256,uint256,uint256)")
pub const BALANCER_V3_SWAP_TOPIC_HEX: &str =
    "0x0874b2d545cb271cdbda4e093020c452328b24af12382ed62c4d00f5c26709db";

sol! {
    /// Balancer V3 Vault & Pool read interfaces for Multicall3 hydration.
    function getPoolTokens(address pool) external view returns (address[] memory tokens);
    function getPoolTokenInfo(address pool) external view returns (
        address[] memory tokens,
        uint256[] memory tokenInfo,
        uint256[] memory balancesRaw,
        uint256[] memory lastBalancesLiveScaled18
    );
    function getStaticSwapFeePercentage(address pool) external view returns (uint256);
    function getNormalizedWeights() external view returns (uint256[] memory);
    function getAmplificationParameter() external view returns (uint256 value, bool isUpdating, uint256 precision);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BalancerV3Kind {
    Weighted,
    Stable,
}

/// 2-token projection of a Balancer V3 pool for exact-in quoting.
#[derive(Clone, Copy, Debug)]
pub struct BalancerV3State {
    pub pool: Address,
    pub kind: BalancerV3Kind,
    pub token0: Address,
    pub token1: Address,
    pub decimals0: u8,
    pub decimals1: u8,
    pub balance0: U256,
    pub balance1: U256,
    /// Normalized weights in WAD (1e18) for Weighted pools (e.g. 0.5e18, 0.5e18 or 0.8e18, 0.2e18).
    pub weight0_wad: u128,
    pub weight1_wad: u128,
    /// Amplification parameter A (unscaled, e.g. 100 or 2000) for Stable pools.
    pub amp: u64,
    /// Static swap fee percentage in WAD (1e18 = 100%, 3e15 = 0.30%, 5e14 = 0.05%).
    pub swap_fee_wad: u128,
}

impl Default for BalancerV3State {
    fn default() -> Self {
        Self {
            pool: Address::ZERO,
            kind: BalancerV3Kind::Weighted,
            token0: Address::ZERO,
            token1: Address::ZERO,
            decimals0: 18,
            decimals1: 18,
            balance0: U256::ZERO,
            balance1: U256::ZERO,
            weight0_wad: 500_000_000_000_000_000,
            weight1_wad: 500_000_000_000_000_000,
            amp: 100,
            swap_fee_wad: 3_000_000_000_000_000, // 0.30%
        }
    }
}

/// Exact StableSwap 2-token invariant D via Newton-Raphson (scaled18 f64 with exact convergence).
fn stableswap_invariant_d(x: f64, y: f64, amp: f64) -> f64 {
    let s = x + y;
    if s <= 0.0 || x <= 0.0 || y <= 0.0 {
        return 0.0;
    }
    let ann = amp * 4.0; // A * n^n with n = 2 => 4A
    let mut d = s;
    for _ in 0..32 {
        let d_p = (d * d * d) / (4.0 * x * y);
        let d_prev = d;
        d = (ann * s + 2.0 * d_p) * d / ((ann - 1.0) * d + 3.0 * d_p);
        if (d - d_prev).abs() <= d * 1e-13 + 1e-9 {
            break;
        }
    }
    d
}

/// Solve for new y given new x and invariant D in 2-token StableSwap.
fn stableswap_get_y(x_new: f64, d: f64, amp: f64) -> f64 {
    let ann = amp * 4.0;
    let c = (d * d * d) / (4.0 * x_new * ann);
    let b = x_new + d / ann;
    let mut y = d;
    for _ in 0..32 {
        let y_prev = y;
        y = (y * y + c) / (2.0 * y + b - d);
        if (y - y_prev).abs() <= y * 1e-13 + 1e-9 {
            break;
        }
    }
    y
}

/// Exact-in Balancer V3 quote (Weighted or StableSwap), strictly capped by real pool balance.
pub fn quote(state: &BalancerV3State, zero_for_one: bool, amount_in: U256) -> U256 {
    if amount_in.is_zero() || state.swap_fee_wad >= 1_000_000_000_000_000_000u128 {
        return U256::ZERO;
    }
    let (bal_in, bal_out, dec_in, dec_out, w_in, w_out) = if zero_for_one {
        (state.balance0, state.balance1, state.decimals0, state.decimals1, state.weight0_wad, state.weight1_wad)
    } else {
        (state.balance1, state.balance0, state.decimals1, state.decimals0, state.weight1_wad, state.weight0_wad)
    };
    if bal_in.is_zero() || bal_out.is_zero() {
        return U256::ZERO;
    }

    let fee_frac = state.swap_fee_wad as f64 / 1e18;
    let net_in_raw = u256_to_f64(amount_in) * (1.0 - fee_frac);
    let bi = u256_to_f64(bal_in);
    let bo = u256_to_f64(bal_out);
    if !(net_in_raw > 0.0 && bi > 0.0 && bo > 0.0) {
        return U256::ZERO;
    }

    // Balancer V3 max-in ratio safety (30% of pool balance for Weighted pools).
    let out_raw = match state.kind {
        BalancerV3Kind::Weighted => {
            if w_in == 0 || w_out == 0 || net_in_raw > bi * 0.30 {
                return U256::ZERO;
            }
            let base = bi / (bi + net_in_raw);
            let exp = w_in as f64 / w_out as f64;
            bo * (1.0 - base.powf(exp))
        }
        BalancerV3Kind::Stable => {
            let scale_in = 10f64.powi(dec_in as i32);
            let scale_out = 10f64.powi(dec_out as i32);
            let x = bi / scale_in;
            let y = bo / scale_out;
            let dx = net_in_raw / scale_in;
            let amp = (state.amp.max(1)) as f64;
            let d = stableswap_invariant_d(x, y, amp);
            if d <= 0.0 {
                return U256::ZERO;
            }
            let y_new = stableswap_get_y(x + dx, d, amp);
            if !(y_new > 0.0 && y_new < y) {
                return U256::ZERO;
            }
            (y - y_new) * scale_out
        }
    };

    if !(out_raw > 0.0 && out_raw.is_finite()) {
        return U256::ZERO;
    }
    let out = f64_to_u256(out_raw);
    let safe_cap = bal_out.saturating_mul(U256::from(9950u64)) / U256::from(10_000u64);
    if out > safe_cap {
        return U256::ZERO;
    }
    out
}

pub fn spot_rate(state: &BalancerV3State, zero_for_one: bool) -> f64 {
    if state.swap_fee_wad >= 1_000_000_000_000_000_000u128 {
        return 0.0;
    }
    let (bal_in, bal_out, dec_in, dec_out, w_in, w_out) = if zero_for_one {
        (state.balance0, state.balance1, state.decimals0, state.decimals1, state.weight0_wad, state.weight1_wad)
    } else {
        (state.balance1, state.balance0, state.decimals1, state.decimals0, state.weight1_wad, state.weight0_wad)
    };
    if bal_in.is_zero() || bal_out.is_zero() {
        return 0.0;
    }
    let fee_mult = 1.0 - state.swap_fee_wad as f64 / 1e18;
    match state.kind {
        BalancerV3Kind::Weighted => {
            if w_in == 0 || w_out == 0 { return 0.0; }
            (u256_to_f64(bal_out) / u256_to_f64(bal_in)) * (w_in as f64 / w_out as f64) * fee_mult
        }
        BalancerV3Kind::Stable => {
            // Numerical derivative around tiny probe for exact StableSwap marginal rate
            let probe = U256::from(10u128.pow(dec_in.saturating_sub(2) as u32).max(100));
            let out = quote(state, zero_for_one, probe);
            if out.is_zero() {
                let dec_adj = 10f64.powi(dec_out as i32 - dec_in as i32);
                return dec_adj * fee_mult;
            }
            u256_to_f64(out) / u256_to_f64(probe)
        }
    }
}

/// Sample a Balancer V3 pool into a QuotedPool ladder for PoolGraph routing.
pub fn to_quoted_pool(state: &BalancerV3State) -> QuotedPool {
    let build = |zfo: bool| -> Ladder {
        let dec_in = if zfo { state.decimals0 } else { state.decimals1 };
        let unit = 10u128.pow(dec_in.saturating_sub(1) as u32).max(1);
        let mults = [1u128, 3, 10, 30, 60, 120, 240, 500, 1000, 2000];
        let mut l = Ladder::default();
        for i in 0..LEVELS {
            let inp = unit.saturating_mul(mults[i]);
            let out = quote(state, zfo, U256::from(inp));
            if out.is_zero() {
                break;
            }
            l.inputs[i] = inp;
            l.outputs[i] = out.try_into().unwrap_or(0);
        }
        l
    };
    QuotedPool { forward: build(true), reverse: build(false) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn balancer_v3_weighted_80_20_and_50_50_exact() {
        let wad = 1_000_000_000_000_000_000u128;
        // 50/50 weighted pool matches Uniswap V2 x*y=k!
        let p50 = BalancerV3State {
            pool: Address::with_last_byte(0x88),
            kind: BalancerV3Kind::Weighted,
            token0: Address::with_last_byte(0x01),
            token1: Address::with_last_byte(0x02),
            decimals0: 18,
            decimals1: 18,
            balance0: U256::from(1000u128 * wad),
            balance1: U256::from(1000u128 * wad),
            weight0_wad: 500_000_000_000_000_000,
            weight1_wad: 500_000_000_000_000_000,
            amp: 0,
            swap_fee_wad: 3_000_000_000_000_000, // 0.30%
        };
        let dx = U256::from(10u128 * wad);
        let out = quote(&p50, true, dx);
        let v2_expected = (10.0 * 0.997 * 1000.0) / (1000.0 + 10.0 * 0.997);
        let out_f = u256_to_f64(out) / 1e18;
        assert!((out_f - v2_expected).abs() < 1e-4, "out={out_f} expected={v2_expected}");

        // 80/20 pool gives ~4x spot rate on token0 -> token1!
        let p80 = BalancerV3State {
            weight0_wad: 800_000_000_000_000_000,
            weight1_wad: 200_000_000_000_000_000,
            ..p50
        };
        assert!((spot_rate(&p80, true) - 4.0 * 0.997).abs() < 1e-4);
    }

    #[test]
    fn balancer_v3_stableswap_low_slippage_across_decimals() {
        // USDC (6 dec) / USDe (18 dec) StableSwap pool with A=200
        let s = BalancerV3State {
            pool: Address::with_last_byte(0x89),
            kind: BalancerV3Kind::Stable,
            token0: Address::with_last_byte(0x01),
            token1: Address::with_last_byte(0x02),
            decimals0: 6,
            decimals1: 18,
            balance0: U256::from(1_000_000u128 * 1_000_000), // 1M USDC
            balance1: U256::from(1_000_000u128 * 10u128.pow(18)), // 1M USDe
            amp: 200,
            swap_fee_wad: 400_000_000_000_000, // 4 bps
            ..Default::default()
        };
        // Swap 50,000 USDC (5% of pool) -> should get ~49,975 USDe (very low slippage!)
        let out = quote(&s, true, U256::from(50_000u128 * 1_000_000));
        let out_usde = u256_to_f64(out) / 1e18;
        assert!(out_usde > 49_900.0 && out_usde < 49_990.0, "out_usde={out_usde}");
    }
}
