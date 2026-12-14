//! Uniswap Protocol Fee Jar / Firepit arbitrage monitor, basket valuation, and calldata encoder.
//!
//! Uniswap's Firepit (`0x0d5cd355e2abeb8fb1552f56c965b867346d6721`) burns a fixed threshold of
//! 4,000 UNI to release any chosen basket of ERC-20 protocol fees held in the TokenJar
//! (`0xf38521f130fcCF29dB1961597bc5d2B60F995f85`).
//!
//! This module tracks BOTH:
//! 1. Immediately releasable ERC-20 balances inside `TokenJar`, and
//! 2. Uncollected Uniswap V2 / V3 / V4 protocol fee balances accruing in pools (so the engine
//!    monitors pipeline fill ratio and fires the exact block releasable value exceeds 4,000 UNI + gas).

use super::abi::{FlashKind, executeFirepitReleaseCall, to_liq_abi_step};
use super::oracle::{
    TOKEN_CBBTC, TOKEN_DAI, TOKEN_LINK, TOKEN_UNI, TOKEN_USDC, TOKEN_USDT, TOKEN_WBTC, TOKEN_WETH, TOKEN_WSTETH,
};
use crate::types::SwapStep;
use alloy_primitives::{Address, Bytes, U256, address};
use alloy_sol_types::SolCall;

/// Canonical Uniswap Protocol Fee Firepit (ResourceManager / Releaser) on Ethereum mainnet.
pub const UNISWAP_FIREPIT: Address = address!("0d5cd355e2abeb8fb1552f56c965b867346d6721");
/// Canonical Uniswap Protocol Fee TokenJar on Ethereum mainnet.
pub const UNISWAP_TOKEN_JAR: Address = address!("f38521f130fcCF29dB1961597bc5d2B60F995f85");
/// Canonical Uniswap V4 PoolManager on Ethereum mainnet (for `protocolFeesAccrued`).
pub const UNISWAP_V4_POOL_MANAGER: Address = address!("000000000004444c5dc75cB358380D2e3dE08A90");

/// Default Firepit UNI burn threshold: 4,000 UNI (18 decimals).
pub const FIREPIT_UNI_THRESHOLD_WAD: u128 = 4_000_000_000_000_000_000_000;
pub const WAD: u128 = 1_000_000_000_000_000_000;
/// Maximum number of ERC-20 fee tokens tracked in the TokenJar basket.
pub const MAX_FIREPIT_ASSETS: usize = 32;

/// Firepit.threshold() -> uint256 selector (0x42cde4e8).
pub const SEL_FIREPIT_THRESHOLD: [u8; 4] = [0x42, 0xcd, 0xe4, 0xe8];
/// IERC20.balanceOf(address) -> uint256 selector (0x70a08231).
pub const SEL_ERC20_BALANCE_OF: [u8; 4] = [0x70, 0xa0, 0x82, 0x31];
/// IUniswapV3Pool.protocolFees() -> (uint128, uint128) selector (0x1ad8b03b).
pub const SEL_V3_PROTOCOL_FEES: [u8; 4] = [0x1a, 0xd8, 0xb0, 0x3b];
/// IPoolManager.protocolFeesAccrued(address) -> uint256 selector (0x97e8cd4e).
pub const SEL_V4_PROTOCOL_FEES_ACCRUED: [u8; 4] = [0x97, 0xe8, 0xcd, 0x4e];

/// Base gas overhead for Firepit flashloan + burn + release (excluding per-asset swaps).
pub const FIREPIT_BASE_GAS: u64 = 240_000;
/// Marginal gas cost per released asset (transfer + DEX swap leg).
pub const FIREPIT_PER_ASSET_GAS: u64 = 115_000;

/// Fee balances and WETH valuation for one ERC-20 asset in the Uniswap protocol fee pipeline.
#[derive(Clone, Copy, Debug, Default)]
pub struct FirepitAssetBalance {
    pub token: Address,
    pub decimals: u8,
    /// Immediately releasable ERC-20 balance sitting inside TokenJar.
    pub jar_balance: u128,
    /// Uncollected V2 protocol fee equivalent (LP feeTo share converted to underlying).
    pub uncollected_v2: u128,
    /// Uncollected V3 `pool.protocolFees()` accrued across tracked V3 pools.
    pub uncollected_v3: u128,
    /// Uncollected V4 `PoolManager.protocolFeesAccrued(currency)`.
    pub uncollected_v4: u128,
    /// Spot value in WETH wei per 1 full token unit (10^decimals).
    pub price_weth_wad: u128,
    pub active: bool,
}

impl FirepitAssetBalance {
    #[inline]
    pub fn amount_to_weth(&self, amount: u128) -> u128 {
        if amount == 0 || self.price_weth_wad == 0 {
            return 0;
        }
        let mut scale = U256::from(1u64);
        for _ in 0..self.decimals.min(36) {
            scale = scale.saturating_mul(U256::from(10u64));
        }
        (U256::from(amount).saturating_mul(U256::from(self.price_weth_wad)) / scale).saturating_to::<u128>()
    }

    #[inline]
    pub fn jar_value_weth(&self) -> u128 {
        self.amount_to_weth(self.jar_balance)
    }

    #[inline]
    pub fn uncollected_total_weth(&self) -> u128 {
        self.amount_to_weth(self.uncollected_v2)
            .saturating_add(self.amount_to_weth(self.uncollected_v3))
            .saturating_add(self.amount_to_weth(self.uncollected_v4))
    }
}

/// Complete Firepit profitability & pipeline valuation snapshot.
#[derive(Clone, Copy, Debug)]
pub struct FirepitValuation {
    /// Total WETH value of selected positive-EV assets currently inside TokenJar.
    pub releasable_weth: u128,
    /// Uncollected V2 fee value in WETH.
    pub uncollected_v2_weth: u128,
    /// Uncollected V3 fee value in WETH.
    pub uncollected_v3_weth: u128,
    /// Uncollected V4 fee value in WETH.
    pub uncollected_v4_weth: u128,
    /// Combined TokenJar + uncollected V2/V3/V4 pipeline value in WETH.
    pub total_pipeline_weth: u128,
    /// Cost to acquire `uni_threshold` (4,000 UNI) in WETH wei.
    pub uni_cost_weth: u128,
    /// Gas reserve in WETH wei (`estimated_gas * base_fee_wei`).
    pub gas_reserve_weth: u128,
    /// Signed net profit in WETH wei (`releasable_weth - uni_cost_weth - gas_reserve_weth`).
    pub net_profit_weth: i128,
    /// Fill ratio in bps (`releasable_weth * 10_000 / (uni_cost_weth + gas_reserve_weth)`).
    pub fill_ratio_bps: u32,
    /// Filtered release asset list (excludes dust assets whose value <= marginal swap gas).
    pub selected_assets: [Address; MAX_FIREPIT_ASSETS],
    pub selected_count: usize,
    pub estimated_gas: u64,
    pub is_profitable: bool,
}

/// Fixed-capacity monitor for Uniswap Firepit / TokenJar protocol fees. Zero heap allocation on scan.
#[derive(Clone, Copy, Debug)]
pub struct FirepitMonitor {
    pub firepit: Address,
    pub token_jar: Address,
    pub uni_token: Address,
    /// Required UNI burn amount in WAD (default 4,000 UNI).
    pub uni_threshold: u128,
    /// Spot WETH wei per 1 UNI (1e18).
    pub uni_price_weth_wad: u128,
    /// Extra slippage/safety margin in bps applied to UNI acquisition cost (e.g. 50 = 0.50%).
    pub safety_margin_bps: u16,
    assets: [FirepitAssetBalance; MAX_FIREPIT_ASSETS],
    asset_count: usize,
}

impl Default for FirepitMonitor {
    fn default() -> Self {
        Self::mainnet_default()
    }
}

impl FirepitMonitor {
    pub const fn empty() -> Self {
        Self {
            firepit: UNISWAP_FIREPIT,
            token_jar: UNISWAP_TOKEN_JAR,
            uni_token: TOKEN_UNI,
            uni_threshold: FIREPIT_UNI_THRESHOLD_WAD,
            uni_price_weth_wad: 0,
            safety_margin_bps: 50,
            assets: [FirepitAssetBalance {
                token: Address::ZERO,
                decimals: 18,
                jar_balance: 0,
                uncollected_v2: 0,
                uncollected_v3: 0,
                uncollected_v4: 0,
                price_weth_wad: 0,
                active: false,
            }; MAX_FIREPIT_ASSETS],
            asset_count: 0,
        }
    }

    /// Pre-seeded with canonical Ethereum mainnet Firepit, TokenJar, 4,000 UNI threshold,
    /// and the top Uniswap fee-generating tokens.
    pub fn mainnet_default() -> Self {
        let mut m = Self::empty();
        let seeds: &[(Address, u8)] = &[
            (TOKEN_WETH, 18),
            (TOKEN_USDC, 6),
            (TOKEN_USDT, 6),
            (TOKEN_WBTC, 8),
            (TOKEN_CBBTC, 8),
            (TOKEN_WSTETH, 18),
            (TOKEN_DAI, 18),
            (TOKEN_LINK, 18),
            (TOKEN_UNI, 18),
        ];
        for &(tok, dec) in seeds {
            let _ = m.upsert_asset(FirepitAssetBalance {
                token: tok,
                decimals: dec,
                jar_balance: 0,
                uncollected_v2: 0,
                uncollected_v3: 0,
                uncollected_v4: 0,
                price_weth_wad: if tok == TOKEN_WETH { WAD } else { 0 },
                active: true,
            });
        }
        m
    }

    pub fn assets(&self) -> &[FirepitAssetBalance] {
        &self.assets[..self.asset_count]
    }

    pub fn assets_mut(&mut self) -> &mut [FirepitAssetBalance] {
        &mut self.assets[..self.asset_count]
    }

    pub fn upsert_asset(&mut self, item: FirepitAssetBalance) -> bool {
        if item.token == Address::ZERO {
            return false;
        }
        for i in 0..self.asset_count {
            if self.assets[i].token == item.token {
                self.assets[i] = item;
                return true;
            }
        }
        if self.asset_count >= MAX_FIREPIT_ASSETS {
            return false;
        }
        self.assets[self.asset_count] = item;
        self.asset_count += 1;
        true
    }

    pub fn update_jar_balance(&mut self, token: Address, balance: u128) {
        for i in 0..self.asset_count {
            if self.assets[i].token == token {
                self.assets[i].jar_balance = balance;
                return;
            }
        }
    }

    pub fn update_uncollected(&mut self, token: Address, v2: u128, v3: u128, v4: u128) {
        for i in 0..self.asset_count {
            if self.assets[i].token == token {
                self.assets[i].uncollected_v2 = v2;
                self.assets[i].uncollected_v3 = v3;
                self.assets[i].uncollected_v4 = v4;
                return;
            }
        }
    }

    pub fn update_price_weth(&mut self, token: Address, price_weth_wad: u128) {
        if token == self.uni_token {
            self.uni_price_weth_wad = price_weth_wad;
        }
        for i in 0..self.asset_count {
            if self.assets[i].token == token {
                self.assets[i].price_weth_wad = price_weth_wad;
            }
        }
    }

    /// Evaluates TokenJar basket value vs `uni_threshold` (4,000 UNI) + gas reserve.
    /// Filters out dust assets whose WETH value does not cover their marginal release+swap gas.
    /// Pass `uni_cost_override_weth` when a live DEX quote for `4,000 UNI` is available.
    pub fn evaluate(&self, base_fee_wei: u128, uni_cost_override_weth: Option<u128>) -> FirepitValuation {
        let mut selected = [Address::ZERO; MAX_FIREPIT_ASSETS];
        let mut selected_count = 0usize;
        let mut releasable_weth = 0u128;
        let mut uncollected_v2_weth = 0u128;
        let mut uncollected_v3_weth = 0u128;
        let mut uncollected_v4_weth = 0u128;

        // Marginal gas cost to release & swap one non-WETH ERC-20 token (WETH needs no swap).
        let marginal_swap_gas_weth = base_fee_wei.saturating_mul(FIREPIT_PER_ASSET_GAS as u128);
        let marginal_weth_gas_weth = base_fee_wei.saturating_mul(35_000u128);

        for i in 0..self.asset_count {
            let a = &self.assets[i];
            if !a.active {
                continue;
            }
            uncollected_v2_weth = uncollected_v2_weth.saturating_add(a.amount_to_weth(a.uncollected_v2));
            uncollected_v3_weth = uncollected_v3_weth.saturating_add(a.amount_to_weth(a.uncollected_v3));
            uncollected_v4_weth = uncollected_v4_weth.saturating_add(a.amount_to_weth(a.uncollected_v4));

            let jv = a.jar_value_weth();
            let threshold_gas = if a.token == TOKEN_WETH { marginal_weth_gas_weth } else { marginal_swap_gas_weth };
            if jv > threshold_gas && selected_count < MAX_FIREPIT_ASSETS {
                selected[selected_count] = a.token;
                selected_count += 1;
                releasable_weth = releasable_weth.saturating_add(jv);
            }
        }

        let estimated_gas = FIREPIT_BASE_GAS.saturating_add((selected_count as u64).saturating_mul(FIREPIT_PER_ASSET_GAS));
        let gas_reserve_weth = base_fee_wei.saturating_mul(estimated_gas as u128);

        let raw_uni_cost = uni_cost_override_weth.unwrap_or_else(|| {
            (U256::from(self.uni_threshold).saturating_mul(U256::from(self.uni_price_weth_wad)) / U256::from(WAD))
                .saturating_to::<u128>()
        });
        let uni_cost_with_margin = raw_uni_cost.saturating_mul(10_000u128 + self.safety_margin_bps as u128) / 10_000u128;
        let total_cost = uni_cost_with_margin.saturating_add(gas_reserve_weth);

        let net_profit_weth = if releasable_weth >= total_cost {
            (releasable_weth - total_cost).min(i128::MAX as u128) as i128
        } else {
            -((total_cost - releasable_weth).min(i128::MAX as u128) as i128)
        };

        let fill_ratio_bps = if total_cost > 0 {
            (U256::from(releasable_weth).saturating_mul(U256::from(10_000u64)) / U256::from(total_cost))
                .saturating_to::<u32>()
        } else {
            0
        };

        let total_pipeline_weth = releasable_weth
            .saturating_add(uncollected_v2_weth)
            .saturating_add(uncollected_v3_weth)
            .saturating_add(uncollected_v4_weth);

        let is_profitable = selected_count > 0 && raw_uni_cost > 0 && net_profit_weth > 0;

        FirepitValuation {
            releasable_weth,
            uncollected_v2_weth,
            uncollected_v3_weth,
            uncollected_v4_weth,
            total_pipeline_weth,
            uni_cost_weth: uni_cost_with_margin,
            gas_reserve_weth,
            net_profit_weth,
            fill_ratio_bps,
            selected_assets: selected,
            selected_count,
            estimated_gas,
            is_profitable,
        }
    }
}

/// Encodes `FlashLiquidator.executeFirepitRelease(...)` calldata matching the shared ABI contract.
#[allow(clippy::too_many_arguments)]
pub fn encode_execute_firepit_release(
    firepit: Address,
    token_jar: Address,
    uni_token: Address,
    uni_threshold: U256,
    release_assets: &[Address],
    flash_kind: FlashKind,
    swap_steps: &[SwapStep],
    min_profit: U256,
    coinbase_bid: U256,
) -> Bytes {
    assert!(firepit != Address::ZERO && token_jar != Address::ZERO, "firepit and token_jar must be non-zero");
    assert!(!uni_threshold.is_zero(), "uni_threshold must be > 0");
    assert!(!release_assets.is_empty(), "release_assets must be non-empty");
    let call = executeFirepitReleaseCall {
        firepit,
        tokenJar: token_jar,
        uniToken: uni_token,
        uniThreshold: uni_threshold,
        releaseAssets: release_assets.to_vec(),
        flashKind: flash_kind as u8,
        swapSteps: swap_steps.iter().map(to_liq_abi_step).collect(),
        minProfit: min_profit,
        coinbaseBid: coinbase_bid,
    };
    Bytes::from(call.abi_encode())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::VenueKind;

    #[test]
    fn firepit_basket_valuation_filters_dust_tracks_v2_v3_v4_and_checks_4000_uni_threshold() {
        let mut mon = FirepitMonitor::mainnet_default();
        assert_eq!(mon.firepit, UNISWAP_FIREPIT);
        assert_eq!(mon.uni_threshold, 4_000 * WAD);

        // Suppose ETH = $3,000, UNI = $7.50 -> 1 UNI = 0.0025 WETH -> 4,000 UNI = 10.0 WETH (+0.5% margin = 10.05 WETH).
        mon.update_price_weth(TOKEN_UNI, 2_500_000_000_000_000); // 0.0025 WETH
        mon.update_price_weth(TOKEN_USDC, 333_333_333_333_333);  // 1 USDC = 1/3000 WETH
        mon.update_price_weth(TOKEN_WBTC, 30 * WAD);             // 1 WBTC = 30 WETH
        mon.update_price_weth(TOKEN_LINK, 5_000_000_000_000_000); // 0.005 WETH

        // Below threshold: 6 WETH + 9,000 USDC (3 WETH) = 9 WETH < 10.05 WETH
        mon.update_jar_balance(TOKEN_WETH, 6 * WAD);
        mon.update_jar_balance(TOKEN_USDC, 9_000_000_000); // 9,000 USDC
        // Dust LINK (0.001 LINK = 5e12 wei < marginal gas at 20 gwei = 2.3e15 wei) -> must be excluded!
        mon.update_jar_balance(TOKEN_LINK, 1_000_000_000_000_000);
        // Uncollected V2/V3/V4 fees (0.1 WBTC = 3 WETH across pools)
        mon.update_uncollected(TOKEN_WBTC, 2_000_000, 5_000_000, 3_000_000);

        let val_low = mon.evaluate(20_000_000_000, None);
        assert!(!val_low.is_profitable);
        assert_eq!(val_low.selected_count, 2); // WETH + USDC only; dust LINK excluded
        assert!(val_low.total_pipeline_weth > val_low.releasable_weth);
        assert_eq!(val_low.uncollected_v2_weth, 600_000_000_000_000_000); // 0.02 WBTC = 0.6 WETH
        assert_eq!(val_low.uncollected_v3_weth, 1_500_000_000_000_000_000); // 0.05 WBTC = 1.5 WETH
        assert_eq!(val_low.uncollected_v4_weth, 900_000_000_000_000_000); // 0.03 WBTC = 0.9 WETH

        // Now TokenJar receives 0.1 WBTC (3 WETH) -> total releasable = 12 WETH > 10.05 WETH + gas!
        mon.update_jar_balance(TOKEN_WBTC, 10_000_000); // 0.1 WBTC
        let val_ok = mon.evaluate(20_000_000_000, None);
        assert!(val_ok.is_profitable);
        assert_eq!(val_ok.selected_count, 3);
        assert!(val_ok.net_profit_weth > 1_800_000_000_000_000_000i128);
        assert!(val_ok.fill_ratio_bps > 11_500);
    }

    #[test]
    fn encode_execute_firepit_release_roundtrips_with_4000_uni_threshold() {
        let step = SwapStep {
            kind: VenueKind::UniV3,
            pool: address!("1d42064Fc4Beb5F8aAF85F4617Ae8b3b5B8Bd801"),
            token_in: TOKEN_WETH,
            token_out: TOKEN_UNI,
            fee: 3000,
            tick_spacing: 60,
            ..SwapStep::default()
        };
        let assets = [TOKEN_WETH, TOKEN_USDC, TOKEN_WBTC];
        let cd = encode_execute_firepit_release(
            UNISWAP_FIREPIT,
            UNISWAP_TOKEN_JAR,
            TOKEN_UNI,
            U256::from(FIREPIT_UNI_THRESHOLD_WAD),
            &assets,
            FlashKind::FlashAuto,
            &[step],
            U256::from(100_000_000_000_000_000u128),
            U256::from(9_000u64),
        );
        assert_eq!(&cd[..4], &executeFirepitReleaseCall::SELECTOR);
        let dec = executeFirepitReleaseCall::abi_decode(&cd).expect("decodes cleanly");
        assert_eq!(dec.firepit, UNISWAP_FIREPIT);
        assert_eq!(dec.tokenJar, UNISWAP_TOKEN_JAR);
        assert_eq!(dec.uniToken, TOKEN_UNI);
        assert_eq!(dec.uniThreshold, U256::from(FIREPIT_UNI_THRESHOLD_WAD));
        assert_eq!(dec.releaseAssets, assets.to_vec());
        assert_eq!(dec.flashKind, FlashKind::FlashAuto as u8);
    }
}
