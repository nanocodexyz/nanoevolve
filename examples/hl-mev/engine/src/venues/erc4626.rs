//! ERC-4626 vault deposit/redeem conversion math.

use crate::types::Erc4626State;
use alloy_primitives::U256;

pub fn quote(state: &Erc4626State, zero_for_one: bool, amount_in: U256) -> U256 {
    if amount_in.is_zero() { return U256::ZERO; }
    if zero_for_one {
        // deposit: assets -> shares
        if !state.deposit_enabled || state.total_supply == 0 { return U256::ZERO; }
        // shares = assets * totalSupply / totalAssets (U256 to avoid overflow)
        let total_supply = U256::from(state.total_supply);
        let total_assets = U256::from(state.total_assets);
        if total_assets.is_zero() { return U256::ZERO; }
        amount_in * total_supply / total_assets
    } else {
        // redeem: shares -> assets
        if !state.redeem_enabled || state.total_supply == 0 || state.total_assets == 0 { return U256::ZERO; }
        let total_supply = U256::from(state.total_supply);
        let total_assets = U256::from(state.total_assets);
        amount_in * total_assets / total_supply
    }
}

pub fn spot_rate(state: &Erc4626State, zero_for_one: bool) -> f64 {
    if state.total_supply == 0 || state.total_assets == 0 { return 0.0; }
    if zero_for_one {
        state.total_supply as f64 / state.total_assets as f64
    } else {
        state.total_assets as f64 / state.total_supply as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_deposit_redeem() {
        let s = Erc4626State {
            total_assets: 1_000_000_000_000_000_000_000,
            total_supply: 900_000_000_000_000_000_000,
            deposit_enabled: true,
            redeem_enabled: true,
        };
        let shares = quote(&s, true, U256::from(1_000_000_000_000_000_000u128));
        assert!(shares > U256::ZERO);
        let assets = quote(&s, false, shares);
        // Round-trip should be close to original (minus rounding)
        assert!(assets <= U256::from(1_000_000_000_000_000_000u128));
    }
}
