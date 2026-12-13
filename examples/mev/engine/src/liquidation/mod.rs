//! Multi-protocol atomic flash-liquidation engine + mempool oracle backrunner.
//!
//! Unifies:
//! - **Morpho Blue** native callback flash-liquidations (`onMorphoLiquidate`, zero flashloan fee).
//! - **Aave V3** flash-liquidations via Morpho Blue / Balancer V2 flashloans.
//! - **Compound V3 (Comet)** atomic `absorb` + discounted `buyCollateral`.
//! - **Oracle Mempool Backrunning** (`OracleWatcher`) decoding pending Chainlink OCR2/OCR1,
//!   Pyth, and Chronicle price updates to land `[oracle_tx, flash_liquidate_tx]` bundles in the
//!   exact block a borrower drops below HF < 1.0.
//!
//! Routes seized collateral directly through the existing 9-venue `PoolGraph` and encodes
//! calldata for `FlashLiquidator.sol`. Hot-path scanning uses fixed-capacity arrays (zero alloc).

pub mod aave_v3;
pub mod compound_v3;
pub mod morpho;
pub mod oracle;

use crate::graph::PoolGraph;
use crate::limits::addrs;
use crate::state::discovery::{self, ChainRpc};
use crate::strategy::VenueMath;
use crate::types::{FlashSource, SwapStep, TokenId};
use crate::venues::encode::make_step;
use alloy_primitives::{Address, B256, Bytes, U256};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

pub use aave_v3::{AAVE_V3_ORACLE, AAVE_V3_POOL, AaveLiqPlan, AavePosition};
pub use compound_v3::{COMET_USDC, COMET_USDS, COMET_USDT, COMET_WBTC, COMET_WETH, COMET_WSTETH, CometCollateralSlot, CometLiqPlan};
pub use morpho::{MORPHO_BLUE, MorphoLiqPlan, MorphoMarket, MorphoPosition};
pub use oracle::{OracleFeed, OracleProtocol, OracleUpdate, OracleWatcher};

pub const MAX_MORPHO_MARKETS: usize = 16;
/// Heap-backed (Box<[T]>) to avoid stack overflow: 512 × ~72B = ~36 KB on heap.
pub const MAX_MORPHO_POSITIONS: usize = 512;
/// Heap-backed (Box<[T]>) to avoid stack overflow: 512 × ~128B = ~64 KB on heap.
pub const MAX_AAVE_POSITIONS: usize = 512;
pub const MAX_COMET_SLOTS: usize = 128;
pub const MAX_LIQ_CANDIDATES: usize = 16;
pub const MAX_LIQ_SWAP_STEPS: usize = 2;

/// Which lending protocol generated a liquidation candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiquidationProtocol {
    MorphoBlue,
    AaveV3,
    CompoundV3,
}

/// Protocol-specific payload for a scored liquidation opportunity.
#[derive(Clone, Copy, Debug)]
pub enum LiquidationPayload {
    Morpho {
        market: MorphoMarket,
        borrower: Address,
        seized_assets: U256,
        repaid_shares: U256,
    },
    AaveV3 {
        flash_source: FlashSource,
        collateral_asset: Address,
        debt_asset: Address,
        borrower: Address,
        debt_to_cover: U256,
    },
    CompoundV3 {
        flash_source: FlashSource,
        comet: Address,
        collateral_asset: Address,
        base_asset: Address,
        absorb_borrower: Option<Address>,
        base_amount: U256,
        min_collateral_amount: U256,
    },
}

/// A fully routed and priced liquidation candidate ready for `FlashLiquidator` execution.
#[derive(Clone, Copy, Debug)]
pub struct LiquidationCandidate {
    pub protocol: LiquidationProtocol,
    pub primary_pool: Address,
    pub collateral_token: Address,
    pub debt_token: Address,
    pub estimated_gross_weth: u128,
    pub estimated_gas: u64,
    pub swap_steps: [SwapStep; MAX_LIQ_SWAP_STEPS],
    pub swap_len: usize,
    pub profit_steps: [SwapStep; MAX_LIQ_SWAP_STEPS],
    pub profit_len: usize,
    pub payload: LiquidationPayload,
    pub triggered_by_oracle: Option<B256>,
}

impl LiquidationCandidate {
    /// Encodes final `FlashLiquidator` calldata for the chosen `bid_bps` and `min_profit`.
    pub fn encode_calldata(&self, min_profit: U256, bid_bps: u16) -> Bytes {
        let swap = &self.swap_steps[..self.swap_len];
        let profit = &self.profit_steps[..self.profit_len];
        match self.payload {
            LiquidationPayload::Morpho { market, borrower, seized_assets, repaid_shares } => {
                // Morpho requires exactly one of seized_assets or repaid_shares to be non-zero.
                let (s_amt, r_sh) = if !repaid_shares.is_zero() { (U256::ZERO, repaid_shares) } else { (seized_assets, U256::ZERO) };
                morpho::encode_execute_morpho_liquidation(&market, borrower, s_amt, r_sh, min_profit, bid_bps, swap, profit)
            }
            LiquidationPayload::AaveV3 { flash_source, collateral_asset, debt_asset, borrower, debt_to_cover } => aave_v3::encode_execute_aave_v3_liquidation(
                flash_source,
                collateral_asset,
                debt_asset,
                borrower,
                debt_to_cover,
                min_profit,
                bid_bps,
                swap,
                profit,
            ),
            LiquidationPayload::CompoundV3 { flash_source, comet, collateral_asset, base_asset, absorb_borrower, base_amount, min_collateral_amount } => {
                let mut accs = [Address::ZERO; 1];
                let slice: &[Address] = if let Some(b) = absorb_borrower {
                    accs[0] = b;
                    &accs[..1]
                } else {
                    &[]
                };
                compound_v3::encode_execute_comet_liquidation(
                    flash_source,
                    comet,
                    collateral_asset,
                    base_asset,
                    slice,
                    base_amount,
                    min_collateral_amount,
                    min_profit,
                    bid_bps,
                    swap,
                    profit,
                )
            }
        }
    }
}

/// Unified multi-protocol liquidation scanner + mempool oracle watcher.
///
/// Position arrays are heap-backed (Box<[T]>) to avoid stack overflow with 512-element
/// fixed arrays. Hot-path scan_tob / scan_oracle_backrun still perform ZERO allocations:
/// Box dereferences to a plain slice, so no allocation occurs on each scan.
pub struct LiquidationEngine {
    pub oracle: OracleWatcher,
    morpho_markets: [MorphoMarket; MAX_MORPHO_MARKETS],
    morpho_market_count: usize,
    /// Heap-backed 512-slot array; evicts healthiest (highest HF) position on overflow.
    morpho_positions: Box<[MorphoPosition]>,
    morpho_pos_count: usize,
    /// Heap-backed 512-slot array; evicts healthiest (highest HF) position on overflow.
    aave_positions: Box<[AavePosition]>,
    aave_pos_count: usize,
    comet_slots: [CometCollateralSlot; MAX_COMET_SLOTS],
    comet_slot_count: usize,
}

impl Default for LiquidationEngine {
    fn default() -> Self {
        Self::mainnet_default()
    }
}

impl LiquidationEngine {
    pub fn empty() -> Self {
        Self {
            oracle: OracleWatcher::empty(),
            morpho_markets: [MorphoMarket::default(); MAX_MORPHO_MARKETS],
            morpho_market_count: 0,
            // Heap-allocate so the 512-element array never lives on the call stack.
            morpho_positions: vec![MorphoPosition::default(); MAX_MORPHO_POSITIONS].into_boxed_slice(),
            morpho_pos_count: 0,
            aave_positions: vec![AavePosition::default(); MAX_AAVE_POSITIONS].into_boxed_slice(),
            aave_pos_count: 0,
            comet_slots: [CometCollateralSlot::default(); MAX_COMET_SLOTS],
            comet_slot_count: 0,
        }
    }

    /// Creates a production Ethereum mainnet engine pre-seeded with canonical Chainlink/Pyth feeds,
    /// high-TVL Morpho Blue markets, and Compound V3 Comet collateral reserve slots.
    pub fn mainnet_default() -> Self {
        let mut eng = Self::empty();
        eng.oracle = OracleWatcher::mainnet_default();
        for m in morpho::mainnet_seed_markets() {
            let _ = eng.add_morpho_market(m);
        }
        for s in compound_v3::mainnet_seed_slots() {
            let _ = eng.add_comet_slot(s);
        }
        eng
    }

    pub fn add_morpho_market(&mut self, market: MorphoMarket) -> Option<u16> {
        for i in 0..self.morpho_market_count {
            if self.morpho_markets[i].id == market.id {
                self.morpho_markets[i] = market;
                return Some(i as u16);
            }
        }
        if self.morpho_market_count >= MAX_MORPHO_MARKETS {
            return None;
        }
        let idx = self.morpho_market_count;
        self.morpho_markets[idx] = market;
        self.morpho_market_count += 1;
        Some(idx as u16)
    }

    pub fn upsert_morpho_position(&mut self, pos: MorphoPosition) -> bool {
        // Update existing entry if found.
        for i in 0..self.morpho_pos_count {
            if self.morpho_positions[i].market_idx == pos.market_idx && self.morpho_positions[i].borrower == pos.borrower {
                self.morpho_positions[i] = pos;
                return true;
            }
        }
        // Space available: append.
        if self.morpho_pos_count < MAX_MORPHO_POSITIONS {
            self.morpho_positions[self.morpho_pos_count] = pos;
            self.morpho_pos_count += 1;
            return true;
        }
        // Array full: evict the healthiest (highest HF) position so we always track
        // the 512 closest-to-liquidation borrowers.
        let new_hf = self.morpho_position_hf(&pos);
        let mut evict_idx = usize::MAX;
        let mut worst_hf = new_hf;
        for i in 0..self.morpho_pos_count {
            if !self.morpho_positions[i].active {
                evict_idx = i;
                break;
            }
            let hf = self.morpho_position_hf(&self.morpho_positions[i]);
            if hf > worst_hf {
                worst_hf = hf;
                evict_idx = i;
            }
        }
        if evict_idx < MAX_MORPHO_POSITIONS {
            self.morpho_positions[evict_idx] = pos;
            return true;
        }
        false
    }

    /// Computes a Morpho position's approximate health factor (best-effort; returns MAX if
    /// data is unavailable so healthy positions are preferred for eviction).
    fn morpho_position_hf(&self, pos: &MorphoPosition) -> u128 {
        let midx = pos.market_idx as usize;
        if midx >= self.morpho_market_count || pos.borrow_shares == 0 {
            return u128::MAX;
        }
        let m = &self.morpho_markets[midx];
        if m.oracle_price_e36.is_zero() || m.lltv_wad == 0 {
            return u128::MAX;
        }
        let borrow_assets = morpho::borrow_shares_to_assets_up(pos.borrow_shares, m.total_borrow_assets, m.total_borrow_shares);
        morpho::compute_health_factor_wad(pos.collateral, borrow_assets, m.oracle_price_e36, m.lltv_wad)
    }

    pub fn upsert_aave_position(&mut self, pos: AavePosition) -> bool {
        // Update existing entry (match by borrower + collateral/debt pair).
        for i in 0..self.aave_pos_count {
            if self.aave_positions[i].borrower == pos.borrower
                && self.aave_positions[i].collateral_asset == pos.collateral_asset
                && self.aave_positions[i].debt_asset == pos.debt_asset
            {
                self.aave_positions[i] = pos;
                return true;
            }
        }
        // Space available: append.
        if self.aave_pos_count < MAX_AAVE_POSITIONS {
            self.aave_positions[self.aave_pos_count] = pos;
            self.aave_pos_count += 1;
            return true;
        }
        // Array full: evict the healthiest (highest HF) Aave position.
        let new_hf = aave_v3::position_health_factor_wad(&pos);
        let mut evict_idx = usize::MAX;
        let mut worst_hf = new_hf;
        for i in 0..self.aave_pos_count {
            if !self.aave_positions[i].active {
                evict_idx = i;
                break;
            }
            let hf = aave_v3::position_health_factor_wad(&self.aave_positions[i]);
            if hf > worst_hf {
                worst_hf = hf;
                evict_idx = i;
            }
        }
        if evict_idx < MAX_AAVE_POSITIONS {
            self.aave_positions[evict_idx] = pos;
            return true;
        }
        false
    }

    pub fn add_comet_slot(&mut self, slot: CometCollateralSlot) -> bool {
        for i in 0..self.comet_slot_count {
            if self.comet_slots[i].comet == slot.comet && self.comet_slots[i].collateral_asset == slot.collateral_asset {
                self.comet_slots[i] = slot;
                return true;
            }
        }
        if self.comet_slot_count >= MAX_COMET_SLOTS {
            return false;
        }
        self.comet_slots[self.comet_slot_count] = slot;
        self.comet_slot_count += 1;
        true
    }

    pub fn stats_summary(&self) -> (usize, usize, usize, usize, usize) {
        (self.oracle.feed_count(), self.morpho_market_count, self.morpho_pos_count, self.aave_pos_count, self.comet_slot_count)
    }

    /// Batched single-RTT on-chain refresh of Chainlink prices + Compound V3 collateral reserves
    /// + Morpho Blue market state. Never panics on transient RPC failures.
    /// Fast (<10ms) per-block refresh of all Compound V3 Comet buy-eligibility
    /// (`!isBuyPaused() && getReserves() < targetReserves()`), collateral reserves, and exact `quoteCollateral`.
    pub fn refresh_comet_live(&mut self, rpc: &ChainRpc, block: u64) {
        let tag = format!("0x{block:x}");
        let mut comets: Vec<Address> = Vec::with_capacity(6);
        for i in 0..self.comet_slot_count {
            let s = &self.comet_slots[i];
            if s.active && s.comet != Address::ZERO && !comets.contains(&s.comet) {
                comets.push(s.comet);
            }
        }
        if comets.is_empty() {
            return;
        }
        let mut reqs: Vec<(&'static str, serde_json::Value)> = Vec::with_capacity(comets.len() * 3 + self.comet_slot_count);
        // (kind, idx): 0=getReserves, 1=targetReserves, 2=isBuyPaused, 3=getCollateralReserves
        let mut map: Vec<(u8, usize)> = Vec::with_capacity(reqs.capacity());
        for (ci, &c) in comets.iter().enumerate() {
            reqs.push(("eth_call", json!([{ "to": c, "data": "0x0902f1ac" }, tag])));
            map.push((0, ci));
            reqs.push(("eth_call", json!([{ "to": c, "data": "0x32176c49" }, tag])));
            map.push((1, ci));
            reqs.push(("eth_call", json!([{ "to": c, "data": "0xd8e5f611" }, tag])));
            map.push((2, ci));
        }
        for i in 0..self.comet_slot_count {
            let s = &self.comet_slots[i];
            if !s.active || s.comet == Address::ZERO {
                continue;
            }
            let mut cd = [0u8; 36];
            cd[..4].copy_from_slice(&compound_v3::SEL_GET_COLLATERAL_RESERVES);
            cd[16..36].copy_from_slice(s.collateral_asset.as_slice());
            reqs.push(("eth_call", json!([{ "to": s.comet, "data": format!("0x{}", alloy_primitives::hex::encode(cd)) }, tag])));
            map.push((3, i));
            if s.absorb_borrower != Address::ZERO {
                let mut lcd = [0u8; 36];
                lcd[..4].copy_from_slice(&compound_v3::SEL_IS_LIQUIDATABLE);
                lcd[16..36].copy_from_slice(s.absorb_borrower.as_slice());
                reqs.push(("eth_call", json!([{ "to": s.comet, "data": format!("0x{}", alloy_primitives::hex::encode(lcd)) }, tag])));
                map.push((4, i));
            }
        }
        let resps = rpc.batch(reqs);
        let mut reserves_i = vec![0i128; comets.len()];
        let mut targets_i = vec![0i128; comets.len()];
        let mut paused_b = vec![true; comets.len()];
        for ((kind, idx), resp_opt) in map.into_iter().zip(resps) {
            let Some(val) = resp_opt else { continue };
            let Some(raw) = discovery::hex_value(&val) else { continue };
            if raw.len() < 32 { continue; }
            match kind {
                0 => {
                    // int256 reserves (sign-extended); extract low i128 safely
                    let neg = (raw[0] & 0x80) != 0;
                    let v = i128::from_be_bytes(raw[16..32].try_into().unwrap_or([0u8; 16]));
                    reserves_i[idx] = if neg && v > 0 { i128::MIN } else { v };
                }
                1 => {
                    let u = u128::from_be_bytes(raw[16..32].try_into().unwrap_or([0u8; 16]));
                    targets_i[idx] = u.min(i128::MAX as u128) as i128;
                }
                2 => {
                    paused_b[idx] = raw[31] != 0;
                }
                3 => {
                    self.comet_slots[idx].protocol_reserves = u128::from_be_bytes(raw[16..32].try_into().unwrap_or([0u8; 16]));
                }
                4 => {
                    // Clear stale absorb_borrower if no longer liquidatable on-chain.
                    if raw[31] == 0 {
                        self.comet_slots[idx].absorb_borrower = Address::ZERO;
                        self.comet_slots[idx].absorb_collateral = 0;
                    }
                }
                _ => {}
            }
        }
        // Update buy_open and fetch exact quoteCollateral ONLY for open slots with non-zero reserves
        let mut q_reqs: Vec<(&'static str, serde_json::Value)> = Vec::new();
        let mut q_map: Vec<(usize, u128)> = Vec::new();
        for i in 0..self.comet_slot_count {
            let s = &mut self.comet_slots[i];
            if !s.active || s.comet == Address::ZERO { continue; }
            let open = comets.iter().position(|&c| c == s.comet)
                .map(|ci| !paused_b[ci] && reserves_i[ci] < targets_i[ci])
                .unwrap_or(false);
            s.buy_open = open;
            if open && s.protocol_reserves > 0 {
                let probe: u128 = if s.base_decimals <= 6 {
                    1_000u128 * 10u128.pow(s.base_decimals as u32)
                } else if s.base_decimals == 8 {
                    10_000_000u128 // 0.1 WBTC
                } else {
                    1_000_000_000_000_000_000u128 // 1 WETH / 1 USDS
                };
                let mut cd = [0u8; 68];
                cd[..4].copy_from_slice(&compound_v3::SEL_QUOTE_COLLATERAL);
                cd[16..36].copy_from_slice(s.collateral_asset.as_slice());
                cd[52..68].copy_from_slice(&probe.to_be_bytes());
                q_reqs.push(("eth_call", json!([{ "to": s.comet, "data": format!("0x{}", alloy_primitives::hex::encode(cd)) }, tag])));
                q_map.push((i, probe));
            } else {
                s.exact_quote_base_unit = 0;
                s.exact_quote_col_out = 0;
            }
        }
        if !q_reqs.is_empty() {
            let q_resps = rpc.batch(q_reqs);
            for ((sidx, probe), resp_opt) in q_map.into_iter().zip(q_resps) {
                if let Some(raw) = resp_opt.as_ref().and_then(discovery::hex_value) {
                    if raw.len() >= 32 {
                        let col_out = u128::from_be_bytes(raw[16..32].try_into().unwrap_or([0u8; 16]));
                        if col_out > 0 {
                            self.comet_slots[sidx].exact_quote_base_unit = probe;
                            self.comet_slots[sidx].exact_quote_col_out = col_out;
                        }
                    }
                }
            }
        }
    }

    pub fn refresh_from_rpc(&mut self, rpc: &ChainRpc, block: u64) {
        let tag = format!("0x{block:x}");
        let mut reqs: Vec<(&'static str, serde_json::Value)> = Vec::new();
        // Track what each batch entry corresponds to: (tag_kind, index)
        // 0 = oracle latestRoundData(), 1 = comet getCollateralReserves(asset), 2 = morpho oracle.price()
        let mut map: Vec<(u8, usize)> = Vec::new();

        // 0. Chainlink latestRoundData() selector: 0xfeaf968c
        for i in 0..self.oracle.feed_count() {
            let f = self.oracle.feeds()[i];
            if matches!(f.protocol, OracleProtocol::ChainlinkOcr2 | OracleProtocol::ChainlinkOcr1) && f.proxy != Address::ZERO {
                reqs.push(("eth_call", json!([{ "to": f.proxy, "data": "0xfeaf968c" }, tag])));
                map.push((0, i));
            }
        }

        // 1. Comet getCollateralReserves(address): selector 0x9ff567f8
        // (keccak256("getCollateralReserves(address)")[:4] — previously hardcoded wrong!)
        for i in 0..self.comet_slot_count {
            let s = &self.comet_slots[i];
            if !s.active || s.comet == Address::ZERO {
                continue;
            }
            let mut cd = [0u8; 36];
            cd[..4].copy_from_slice(&[0x9f, 0xf5, 0x67, 0xf8]);
            cd[16..36].copy_from_slice(s.collateral_asset.as_slice());
            reqs.push(("eth_call", json!([{ "to": s.comet, "data": format!("0x{}", alloy_primitives::hex::encode(cd)) }, tag])));
            map.push((1, i));
        }

        // 3. Morpho Blue market(id) totals: selector 0x5c60e39a
        // Returns: (uint128 totalSupplyAssets, uint128 totalSupplyShares,
        //           uint128 totalBorrowAssets, uint128 totalBorrowShares, uint128 lastUpdate, uint128 fee)
        for i in 0..self.morpho_market_count {
            let m = &self.morpho_markets[i];
            if !m.id.is_zero() {
                let mut cd = [0u8; 36];
                cd[..4].copy_from_slice(&[0x5c, 0x60, 0xe3, 0x9a]);
                cd[4..36].copy_from_slice(m.id.as_slice());
                reqs.push(("eth_call", json!([{ "to": MORPHO_BLUE, "data": format!("0x{}", alloy_primitives::hex::encode(cd)) }, tag])));
                map.push((3, i));
            }
        }

        // 4. Top-32 riskiest Morpho positions: re-check via position(bytes32,address) → 0x93c52062
        {
            let mut scored: Vec<(usize, u128)> = (0..self.morpho_pos_count)
                .filter_map(|i| {
                    let p = &self.morpho_positions[i];
                    if !p.active || p.borrow_shares == 0 {
                        return None;
                    }
                    Some((i, self.morpho_position_hf(p)))
                })
                .collect();
            scored.sort_unstable_by_key(|&(_, hf)| hf);
            for &(idx, _) in scored.iter().take(32) {
                let p = &self.morpho_positions[idx];
                let midx = p.market_idx as usize;
                if midx >= self.morpho_market_count {
                    continue;
                }
                let market_id = self.morpho_markets[midx].id;
                // position(bytes32 id, address user) = selector 0x93c52062
                let mut cd = [0u8; 68];
                cd[..4].copy_from_slice(&[0x93, 0xc5, 0x20, 0x62]);
                cd[4..36].copy_from_slice(market_id.as_slice());
                cd[48..68].copy_from_slice(p.borrower.as_slice());
                reqs.push(("eth_call", json!([{ "to": MORPHO_BLUE, "data": format!("0x{}", alloy_primitives::hex::encode(cd)) }, tag])));
                map.push((4, idx));
            }
        }

        // 5. Top-32 riskiest Aave positions: re-check via getUserAccountData(address) → 0xbf92857c
        {
            let mut scored: Vec<(usize, u128)> = (0..self.aave_pos_count)
                .filter_map(|i| {
                    let p = &self.aave_positions[i];
                    if !p.active {
                        return None;
                    }
                    Some((i, if p.account_hf_wad > 0 { p.account_hf_wad } else { u128::MAX }))
                })
                .collect();
            scored.sort_unstable_by_key(|&(_, hf)| hf);
            for &(idx, _) in scored.iter().take(32) {
                let borrower = self.aave_positions[idx].borrower;
                let mut cd = [0u8; 36];
                cd[..4].copy_from_slice(&[0xbf, 0x92, 0x85, 0x7c]);
                cd[16..36].copy_from_slice(borrower.as_slice());
                reqs.push(("eth_call", json!([{ "to": aave_v3::AAVE_V3_POOL, "data": format!("0x{}", alloy_primitives::hex::encode(cd)) }, tag])));
                map.push((5, idx));
            }
        }

        // 2. Morpho Blue oracle.price(): selector 0xa035b1fe
        for i in 0..self.morpho_market_count {
            let m = &self.morpho_markets[i];
            if m.oracle != Address::ZERO {
                reqs.push(("eth_call", json!([{ "to": m.oracle, "data": "0xa035b1fe" }, tag])));
                map.push((2, i));
            }
        }

        if reqs.is_empty() {
            return;
        }
        let resps = rpc.batch(reqs);
        let mut eth_usd_e8 = 0u128;
        let mut btc_usd_e8 = 0u128;
        let mut wsteth_usd_e8 = 0u128;

        for ((kind, idx), resp_opt) in map.into_iter().zip(resps) {
            let Some(val) = resp_opt else { continue };
            let Some(raw) = discovery::hex_value(&val) else { continue };
            match kind {
                0 => {
                    // latestRoundData() -> (roundId, answer, startedAt, updatedAt, answeredInRound)
                    if raw.len() >= 64 && (raw[32] & 0x80) == 0 {
                        let ans = u128::from_be_bytes(raw[48..64].try_into().unwrap_or([0u8; 16]));
                        if ans > 0 {
                            let f = self.oracle.feeds()[idx];
                            self.oracle.update_cached_price(f.aggregator, ans);
                            if f.asset == oracle::TOKEN_WETH && f.decimals == 8 {
                                eth_usd_e8 = ans;
                            } else if f.asset == oracle::TOKEN_WBTC && f.decimals == 8 {
                                btc_usd_e8 = ans;
                            } else if f.asset == oracle::TOKEN_WSTETH && f.decimals == 8 {
                                wsteth_usd_e8 = ans;
                            }
                        }
                    }
                }
                1 => {
                    if raw.len() >= 32 {
                        let res = u128::from_be_bytes(raw[16..32].try_into().unwrap_or([0u8; 16]));
                        self.comet_slots[idx].protocol_reserves = res;
                    }
                }
                2 => {
                    if raw.len() >= 32 {
                        self.morpho_markets[idx].oracle_price_e36 = U256::from_be_slice(&raw[..32]);
                    }
                }
                3 => {
                    // market(bytes32) → (u128 supplyAssets, u128 supplyShares,
                    //                   u128 borrowAssets, u128 borrowShares, u128 lastUpdate, u128 fee)
                    // Each u128 occupies the low 16 bytes of a 32-byte word.
                    if raw.len() >= 128 {
                        let borrow_assets = u128::from_be_bytes(raw[80..96].try_into().unwrap_or([0u8; 16]));
                        let borrow_shares = u128::from_be_bytes(raw[112..128].try_into().unwrap_or([0u8; 16]));
                        self.morpho_markets[idx].total_borrow_assets = borrow_assets;
                        self.morpho_markets[idx].total_borrow_shares = borrow_shares;
                    }
                }
                4 => {
                    // position(bytes32,address) → (uint256 supplyShares, uint128 borrowShares, uint128 collateral)
                    // supplyShares: raw[0..32], borrowShares: raw[48..64], collateral: raw[80..96]
                    if raw.len() >= 96 {
                        let borrow_shares = u128::from_be_bytes(raw[48..64].try_into().unwrap_or([0u8; 16]));
                        let collateral = u128::from_be_bytes(raw[80..96].try_into().unwrap_or([0u8; 16]));
                        if borrow_shares > 0 || collateral > 0 {
                            self.morpho_positions[idx].borrow_shares = borrow_shares;
                            self.morpho_positions[idx].collateral = collateral;
                            self.morpho_positions[idx].active = borrow_shares > 0 && collateral > 0;
                        } else {
                            self.morpho_positions[idx].active = false;
                        }
                    }
                }
                5 => {
                    // getUserAccountData(address) → (u256 totalCollateral, u256 totalDebt,
                    //   u256 availableBorrows, u256 liquidationThreshold, u256 ltv, u256 healthFactor)
                    // healthFactor is the 6th slot = raw[160..192]
                    if raw.len() >= 192 {
                        let hf = U256::from_be_slice(&raw[160..192]);
                        let hf_u128 = hf.saturating_to::<u128>();
                        if hf_u128 > 0 {
                            self.aave_positions[idx].account_hf_wad = hf_u128;
                            // Check total debt; deactivate if zero
                            let total_debt = U256::from_be_slice(&raw[32..64]);
                            self.aave_positions[idx].active = !total_debt.is_zero();
                        } else {
                            self.aave_positions[idx].active = false;
                        }
                    }
                }
                _ => {}
            }
        }

        // Propagate fresh Chainlink USD prices to Comet slots and matching Aave positions.
        self.propagate_oracle_prices_to_positions(eth_usd_e8, btc_usd_e8, wsteth_usd_e8);
    }

    /// Read-only view of watched Morpho Blue markets.
    pub fn morpho_markets(&self) -> &[MorphoMarket] {
        &self.morpho_markets[..self.morpho_market_count]
    }

    /// Read-only view of tracked Morpho Blue borrower positions.
    pub fn morpho_positions(&self) -> &[MorphoPosition] {
        &self.morpho_positions[..self.morpho_pos_count]
    }

    /// Read-only view of tracked Aave V3 borrower positions.
    pub fn aave_positions(&self) -> &[AavePosition] {
        &self.aave_positions[..self.aave_pos_count]
    }

    /// Read-only view of watched Compound V3 Comet collateral slots.
    pub fn comet_slots(&self) -> &[CometCollateralSlot] {
        &self.comet_slots[..self.comet_slot_count]
    }

    fn propagate_oracle_prices_to_positions(&mut self, eth_usd_e8: u128, btc_usd_e8: u128, wsteth_usd_e8: u128) {
        let mut cbbtc_usd_e8 = 0u128;
        let mut usdc_usd_e8 = 0u128;
        let mut usdt_usd_e8 = 0u128;
        let mut dai_usd_e8 = 0u128;
        for f in self.oracle.feeds() {
            if f.decimals != 8 || f.last_answer == 0 {
                continue;
            }
            if f.asset == oracle::TOKEN_CBBTC {
                cbbtc_usd_e8 = f.last_answer;
            } else if f.asset == oracle::TOKEN_USDC {
                usdc_usd_e8 = f.last_answer;
            } else if f.asset == oracle::TOKEN_USDT {
                usdt_usd_e8 = f.last_answer;
            } else if f.asset == oracle::TOKEN_DAI {
                dai_usd_e8 = f.last_answer;
            }
        }
        let lookup_usd = |asset: Address| -> u128 {
            if asset == oracle::TOKEN_WETH {
                eth_usd_e8
            } else if asset == oracle::TOKEN_WBTC {
                btc_usd_e8
            } else if asset == oracle::TOKEN_CBBTC {
                if cbbtc_usd_e8 > 0 { cbbtc_usd_e8 } else { btc_usd_e8 }
            } else if asset == oracle::TOKEN_WSTETH {
                wsteth_usd_e8
            } else if asset == oracle::TOKEN_USDC {
                usdc_usd_e8
            } else if asset == oracle::TOKEN_USDT {
                usdt_usd_e8
            } else if asset == oracle::TOKEN_DAI {
                dai_usd_e8
            } else {
                0
            }
        };

        for i in 0..self.comet_slot_count {
            let s = &mut self.comet_slots[i];
            let bp = lookup_usd(s.base_asset);
            if bp > 0 {
                s.base_price_e8 = bp;
            }
            let cp = lookup_usd(s.collateral_asset);
            if cp > 0 {
                s.collateral_price_e8 = cp;
            }
        }
        for i in 0..self.aave_pos_count {
            let p = &mut self.aave_positions[i];
            if !p.active {
                continue;
            }
            let cp = lookup_usd(p.collateral_asset);
            if cp > 0 {
                p.collateral_price_e8 = cp;
            }
            let dp = lookup_usd(p.debt_asset);
            if dp > 0 {
                p.debt_price_e8 = dp;
            }
        }
    }

    /// Cold-path boot discovery of live Aave V3, Morpho Blue, and Compound V3 borrowers
    /// plus initial Chainlink & Morpho market state from an Ethereum JSON-RPC endpoint.
    ///
    /// Uses reqwest with .no_proxy() so local/private RPC endpoints are never routed through
    /// environment HTTP proxies. Never panics on transient RPC errors; records them in report.errors.
    pub fn discover_borrowers_from_rpc(&mut self, rpc_url: &str, head_block: u64, lookback_blocks: u64) -> DiscoveryReport {
        let mut report = DiscoveryReport { head_block, lookback_blocks, ..DiscoveryReport::default() };
        if rpc_url.trim().is_empty() || head_block == 0 {
            report.errors.push("empty rpc_url or zero head_block".to_string());
            return report;
        }

        // Snapshot read-only configuration needed for async RPC queries.
        let url = rpc_url.trim().to_string();
        let oracle_feeds: Vec<OracleFeed> = self.oracle.feeds().to_vec();
        let morpho_markets: Vec<MorphoMarket> = self.morpho_markets().to_vec();
        let comet_slots: Vec<CometCollateralSlot> = self.comet_slots().to_vec();

        let fetched = if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::spawn(move || match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt.block_on(discover_borrowers_async(url, head_block, lookback_blocks, oracle_feeds, morpho_markets, comet_slots)),
                Err(e) => Err(format!("tokio runtime init failed: {e}")),
            })
            .join()
            .unwrap_or_else(|_| Err("discovery worker thread panicked".to_string()))
        } else {
            match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt.block_on(discover_borrowers_async(url, head_block, lookback_blocks, oracle_feeds, morpho_markets, comet_slots)),
                Err(e) => Err(format!("tokio runtime init failed: {e}")),
            }
        };

        let data = match fetched {
            Ok(d) => d,
            Err(e) => {
                report.errors.push(e);
                return report;
            }
        };

        report.errors.extend(data.errors);
        report.aave_logs_scanned = data.aave_logs_scanned;
        report.aave_borrowers_checked = data.aave_borrowers_checked;
        report.morpho_logs_scanned = data.morpho_logs_scanned;
        report.morpho_borrowers_checked = data.morpho_borrowers_checked;
        report.comet_logs_scanned = data.comet_logs_scanned;
        report.comet_borrowers_checked = data.comet_borrowers_checked;
        report.comet_active_borrowers = data.comet_active_borrowers;

        // 1. Apply fresh Chainlink prices.
        let mut eth_usd_e8 = 0u128;
        let mut btc_usd_e8 = 0u128;
        let mut wsteth_usd_e8 = 0u128;
        for (feed_idx, ans) in data.oracle_answers {
            if feed_idx < self.oracle.feed_count() && ans > 0 {
                let f = self.oracle.feeds()[feed_idx];
                self.oracle.update_cached_price(f.aggregator, ans);
                report.oracle_feeds_refreshed += 1;
                if f.asset == oracle::TOKEN_WETH && f.decimals == 8 {
                    eth_usd_e8 = ans;
                } else if f.asset == oracle::TOKEN_WBTC && f.decimals == 8 {
                    btc_usd_e8 = ans;
                } else if f.asset == oracle::TOKEN_WSTETH && f.decimals == 8 {
                    wsteth_usd_e8 = ans;
                }
            }
        }

        // 2. Apply Morpho market totals & oracle prices BEFORE upserting positions so HF eviction is exact.
        for (midx, tba, tbs, price_e36) in data.morpho_market_updates {
            if midx < self.morpho_market_count {
                if tba > 0 || tbs > 0 {
                    self.morpho_markets[midx].total_borrow_assets = tba;
                    self.morpho_markets[midx].total_borrow_shares = tbs;
                }
                if !price_e36.is_zero() {
                    self.morpho_markets[midx].oracle_price_e36 = price_e36;
                }
                if tba > 0 || tbs > 0 || !price_e36.is_zero() {
                    report.morpho_markets_refreshed += 1;
                }
            }
        }

        // 3. Apply Comet collateral reserves & absorbable borrowers.
        for (sidx, reserves, absorb_borrower, absorb_collateral) in data.comet_slot_updates {
            if sidx < self.comet_slot_count {
                self.comet_slots[sidx].protocol_reserves = reserves;
                if absorb_borrower != Address::ZERO && absorb_collateral > 0 {
                    self.comet_slots[sidx].absorb_borrower = absorb_borrower;
                    self.comet_slots[sidx].absorb_collateral = absorb_collateral;
                    report.comet_absorbable_found += 1;
                }
                report.comet_reserves_refreshed += 1;
            }
        }
        self.propagate_oracle_prices_to_positions(eth_usd_e8, btc_usd_e8, wsteth_usd_e8);

        // 4. Upsert Aave V3 borrowers (already sorted ascending by HF).
        for pos in data.aave_positions {
            let hf = aave_v3::position_health_factor_wad(&pos);
            if self.upsert_aave_position(pos) {
                report.aave_positions_loaded += 1;
                report.min_aave_hf_wad = Some(match report.min_aave_hf_wad {
                    Some(cur) => cur.min(hf),
                    None => hf,
                });
            }
        }

        // 5. Upsert Morpho Blue borrowers (already sorted ascending by HF).
        for pos in data.morpho_positions {
            let hf = self.morpho_position_hf(&pos);
            if self.upsert_morpho_position(pos) {
                report.morpho_positions_loaded += 1;
                if hf < u128::MAX {
                    report.min_morpho_hf_wad = Some(match report.min_morpho_hf_wad {
                        Some(cur) => cur.min(hf),
                        None => hf,
                    });
                }
            }
        }

        report
    }

    /// Incrementally applies intra-block Borrow / Repay / Liquidate / Collateral logs
    /// across Morpho Blue, Aave V3, and Compound V3 with ZERO heap allocations.
    ///
    /// Each tuple is (emitter_address, topic0, topics, data). Handles both topics arrays
    /// that include topic0 at index 0 and arrays containing only indexed arguments [topic1..].
    /// Returns the number of state mutations applied.
    pub fn apply_block_logs(&mut self, logs: &[(Address, [u8; 32], Vec<[u8; 32]>, Vec<u8>)]) -> usize {
        let mut applied = 0usize;

        for (emitter, topic0_arr, topics, data) in logs {
            let emitter = *emitter;
            let topic0 = B256::from(*topic0_arr);

            if emitter == MORPHO_BLUE {
                if topic0 == morpho::TOPIC_BORROW {
                    // Borrow(bytes32 indexed id, address caller, address indexed onBehalf, address indexed receiver, uint256 assets, uint256 shares)
                    // data: [0..32] caller, [32..64] assets, [64..96] shares
                    let Some(id_bytes) = indexed_topic(*topic0_arr, topics, 1) else { continue };
                    let Some(on_behalf_bytes) = indexed_topic(*topic0_arr, topics, 2) else { continue };
                    let Some(assets) = read_u128_word(data, 1) else { continue };
                    let Some(shares) = read_u128_word(data, 2) else { continue };
                    let market_id = B256::from(id_bytes);
                    let Some(midx) = self.find_morpho_market_idx(market_id) else { continue };
                    self.morpho_markets[midx].total_borrow_assets = self.morpho_markets[midx].total_borrow_assets.saturating_add(assets);
                    self.morpho_markets[midx].total_borrow_shares = self.morpho_markets[midx].total_borrow_shares.saturating_add(shares);
                    let borrower = Address::from_slice(&on_behalf_bytes[12..32]);
                    if let Some(pidx) = self.find_morpho_pos_idx(midx as u16, borrower) {
                        self.morpho_positions[pidx].borrow_shares = self.morpho_positions[pidx].borrow_shares.saturating_add(shares);
                        self.morpho_positions[pidx].active = self.morpho_positions[pidx].borrow_shares > 0 && self.morpho_positions[pidx].collateral > 0;
                    }
                    applied += 1;
                } else if topic0 == morpho::TOPIC_REPAY {
                    // Repay(bytes32 indexed id, address caller, address indexed onBehalf, uint256 assets, uint256 shares)
                    // data: [0..32] caller, [32..64] assets, [64..96] shares
                    let Some(id_bytes) = indexed_topic(*topic0_arr, topics, 1) else { continue };
                    let Some(on_behalf_bytes) = indexed_topic(*topic0_arr, topics, 2) else { continue };
                    let Some(assets) = read_u128_word(data, 1) else { continue };
                    let Some(shares) = read_u128_word(data, 2) else { continue };
                    let market_id = B256::from(id_bytes);
                    let Some(midx) = self.find_morpho_market_idx(market_id) else { continue };
                    self.morpho_markets[midx].total_borrow_assets = self.morpho_markets[midx].total_borrow_assets.saturating_sub(assets);
                    self.morpho_markets[midx].total_borrow_shares = self.morpho_markets[midx].total_borrow_shares.saturating_sub(shares);
                    let borrower = Address::from_slice(&on_behalf_bytes[12..32]);
                    if let Some(pidx) = self.find_morpho_pos_idx(midx as u16, borrower) {
                        self.morpho_positions[pidx].borrow_shares = self.morpho_positions[pidx].borrow_shares.saturating_sub(shares);
                        if self.morpho_positions[pidx].borrow_shares == 0 {
                            self.morpho_positions[pidx].active = false;
                        }
                    }
                    applied += 1;
                } else if topic0 == morpho::TOPIC_LIQUIDATE {
                    // Liquidate(bytes32 indexed id, address caller, address indexed borrower,
                    //   uint256 repaidAssets, uint256 repaidShares, uint256 seizedAssets,
                    //   uint256 badDebtAssets, uint256 badDebtShares)
                    // data: [0] caller, [1] repaidAssets, [2] repaidShares, [3] seizedAssets, [4] badDebtAssets, [5] badDebtShares
                    let Some(id_bytes) = indexed_topic(*topic0_arr, topics, 1) else { continue };
                    let Some(borrower_bytes) = indexed_topic(*topic0_arr, topics, 2) else { continue };
                    let Some(repaid_assets) = read_u128_word(data, 1) else { continue };
                    let Some(repaid_shares) = read_u128_word(data, 2) else { continue };
                    let Some(seized_assets) = read_u128_word(data, 3) else { continue };
                    let bad_debt_assets = read_u128_word(data, 4).unwrap_or(0);
                    let bad_debt_shares = read_u128_word(data, 5).unwrap_or(0);
                    let market_id = B256::from(id_bytes);
                    let Some(midx) = self.find_morpho_market_idx(market_id) else { continue };
                    self.morpho_markets[midx].total_borrow_assets =
                        self.morpho_markets[midx].total_borrow_assets.saturating_sub(repaid_assets.saturating_add(bad_debt_assets));
                    self.morpho_markets[midx].total_borrow_shares =
                        self.morpho_markets[midx].total_borrow_shares.saturating_sub(repaid_shares.saturating_add(bad_debt_shares));
                    let borrower = Address::from_slice(&borrower_bytes[12..32]);
                    if let Some(pidx) = self.find_morpho_pos_idx(midx as u16, borrower) {
                        self.morpho_positions[pidx].borrow_shares =
                            self.morpho_positions[pidx].borrow_shares.saturating_sub(repaid_shares.saturating_add(bad_debt_shares));
                        self.morpho_positions[pidx].collateral = self.morpho_positions[pidx].collateral.saturating_sub(seized_assets);
                        if self.morpho_positions[pidx].borrow_shares == 0 || self.morpho_positions[pidx].collateral == 0 {
                            self.morpho_positions[pidx].active = false;
                        }
                    }
                    applied += 1;
                } else if topic0 == morpho::TOPIC_SUPPLY_COLLATERAL {
                    // SupplyCollateral(bytes32 indexed id, address caller, address indexed onBehalf, uint256 assets)
                    // data: [0] caller, [1] assets
                    let Some(id_bytes) = indexed_topic(*topic0_arr, topics, 1) else { continue };
                    let Some(on_behalf_bytes) = indexed_topic(*topic0_arr, topics, 2) else { continue };
                    let Some(assets) = read_u128_word(data, 1) else { continue };
                    let Some(midx) = self.find_morpho_market_idx(B256::from(id_bytes)) else { continue };
                    let borrower = Address::from_slice(&on_behalf_bytes[12..32]);
                    if let Some(pidx) = self.find_morpho_pos_idx(midx as u16, borrower) {
                        self.morpho_positions[pidx].collateral = self.morpho_positions[pidx].collateral.saturating_add(assets);
                        applied += 1;
                    } else if self.morpho_pos_count < MAX_MORPHO_POSITIONS {
                        // Track fresh supplier so an accompanying Borrow in the same block activates them.
                        let _ = self.upsert_morpho_position(MorphoPosition {
                            market_idx: midx as u16,
                            borrower,
                            collateral: assets,
                            borrow_shares: 0,
                            active: false,
                        });
                        applied += 1;
                    }
                } else if topic0 == morpho::TOPIC_WITHDRAW_COLLATERAL {
                    // WithdrawCollateral(bytes32 indexed id, address caller, address indexed onBehalf, address indexed receiver, uint256 assets)
                    // data: [0] caller, [1] assets
                    let Some(id_bytes) = indexed_topic(*topic0_arr, topics, 1) else { continue };
                    let Some(on_behalf_bytes) = indexed_topic(*topic0_arr, topics, 2) else { continue };
                    let Some(assets) = read_u128_word(data, 1) else { continue };
                    let Some(midx) = self.find_morpho_market_idx(B256::from(id_bytes)) else { continue };
                    let borrower = Address::from_slice(&on_behalf_bytes[12..32]);
                    if let Some(pidx) = self.find_morpho_pos_idx(midx as u16, borrower) {
                        self.morpho_positions[pidx].collateral = self.morpho_positions[pidx].collateral.saturating_sub(assets);
                        applied += 1;
                    }
                }
            } else if emitter == AAVE_V3_POOL {
                if topic0 == aave_v3::TOPIC_BORROW {
                    // Borrow(address indexed reserve, address user, address indexed onBehalfOf,
                    //   uint256 amount, uint8 interestRateMode, uint256 borrowRate, uint16 indexed referralCode)
                    // data: [0] user, [1] amount
                    let Some(reserve_bytes) = indexed_topic(*topic0_arr, topics, 1) else { continue };
                    let Some(on_behalf_bytes) = indexed_topic(*topic0_arr, topics, 2) else { continue };
                    let Some(amount) = read_u128_word(data, 1) else { continue };
                    let reserve = Address::from_slice(&reserve_bytes[12..32]);
                    let borrower = Address::from_slice(&on_behalf_bytes[12..32]);
                    for i in 0..self.aave_pos_count {
                        let p = &mut self.aave_positions[i];
                        if p.borrower == borrower && p.debt_asset == reserve {
                            p.debt_balance = p.debt_balance.saturating_add(amount);
                            p.account_hf_wad = 0; // force recompute on next scan
                            p.active = p.collateral_balance > 0 && p.debt_balance > 0;
                            applied += 1;
                        }
                    }
                } else if topic0 == aave_v3::TOPIC_REPAY {
                    // Repay(address indexed reserve, address indexed user, address indexed repayer, uint256 amount, bool useATokens)
                    // data: [0] amount
                    let Some(reserve_bytes) = indexed_topic(*topic0_arr, topics, 1) else { continue };
                    let Some(user_bytes) = indexed_topic(*topic0_arr, topics, 2) else { continue };
                    let Some(amount) = read_u128_word(data, 0) else { continue };
                    let reserve = Address::from_slice(&reserve_bytes[12..32]);
                    let borrower = Address::from_slice(&user_bytes[12..32]);
                    for i in 0..self.aave_pos_count {
                        let p = &mut self.aave_positions[i];
                        if p.borrower == borrower && p.debt_asset == reserve {
                            p.debt_balance = p.debt_balance.saturating_sub(amount);
                            p.account_hf_wad = 0;
                            if p.debt_balance == 0 {
                                p.active = false;
                            }
                            applied += 1;
                        }
                    }
                } else if topic0 == aave_v3::TOPIC_LIQUIDATION_CALL {
                    // LiquidationCall(address indexed collateralAsset, address indexed debtAsset,
                    //   address indexed user, uint256 debtToCover, uint256 liquidatedCollateralAmount,
                    //   address liquidator, bool receiveAToken)
                    // data: [0] debtToCover, [1] liquidatedCollateralAmount
                    let Some(coll_bytes) = indexed_topic(*topic0_arr, topics, 1) else { continue };
                    let Some(debt_bytes) = indexed_topic(*topic0_arr, topics, 2) else { continue };
                    let Some(user_bytes) = indexed_topic(*topic0_arr, topics, 3) else { continue };
                    let Some(debt_cover) = read_u128_word(data, 0) else { continue };
                    let Some(coll_seized) = read_u128_word(data, 1) else { continue };
                    let coll_asset = Address::from_slice(&coll_bytes[12..32]);
                    let debt_asset = Address::from_slice(&debt_bytes[12..32]);
                    let borrower = Address::from_slice(&user_bytes[12..32]);
                    for i in 0..self.aave_pos_count {
                        let p = &mut self.aave_positions[i];
                        if p.borrower == borrower && p.collateral_asset == coll_asset && p.debt_asset == debt_asset {
                            p.debt_balance = p.debt_balance.saturating_sub(debt_cover);
                            p.collateral_balance = p.collateral_balance.saturating_sub(coll_seized);
                            p.account_hf_wad = 0;
                            if p.debt_balance == 0 || p.collateral_balance == 0 {
                                p.active = false;
                            }
                            applied += 1;
                        }
                    }
                }
            } else if emitter == COMET_USDC || emitter == COMET_WETH || emitter == COMET_USDT || emitter == COMET_USDS || emitter == COMET_WBTC || emitter == COMET_WSTETH {
                if topic0 == compound_v3::TOPIC_ABSORB_COLLATERAL {
                    // AbsorbCollateral(address indexed absorber, address indexed borrower, address indexed asset, uint256 collateralAbsorbed, uint256 usdValue)
                    let Some(borrower_bytes) = indexed_topic(*topic0_arr, topics, 2) else { continue };
                    let Some(asset_bytes) = indexed_topic(*topic0_arr, topics, 3) else { continue };
                    let Some(absorbed) = read_u128_word(data, 0) else { continue };
                    let borrower = Address::from_slice(&borrower_bytes[12..32]);
                    let asset = Address::from_slice(&asset_bytes[12..32]);
                    for i in 0..self.comet_slot_count {
                        let s = &mut self.comet_slots[i];
                        if s.comet == emitter && s.collateral_asset == asset {
                            s.protocol_reserves = s.protocol_reserves.saturating_add(absorbed);
                            if s.absorb_borrower == borrower {
                                s.absorb_borrower = Address::ZERO;
                                s.absorb_collateral = 0;
                            }
                            applied += 1;
                        }
                    }
                } else if topic0 == compound_v3::TOPIC_BUY_COLLATERAL {
                    // BuyCollateral(address indexed buyer, address indexed asset, uint256 baseAmount, uint256 collateralAmount)
                    let Some(asset_bytes) = indexed_topic(*topic0_arr, topics, 2) else { continue };
                    let Some(coll_bought) = read_u128_word(data, 1) else { continue };
                    let asset = Address::from_slice(&asset_bytes[12..32]);
                    for i in 0..self.comet_slot_count {
                        let s = &mut self.comet_slots[i];
                        if s.comet == emitter && s.collateral_asset == asset {
                            s.protocol_reserves = s.protocol_reserves.saturating_sub(coll_bought);
                            applied += 1;
                        }
                    }
                }
            }
        }

        applied
    }

    #[inline]
    fn find_morpho_market_idx(&self, id: B256) -> Option<usize> {
        for i in 0..self.morpho_market_count {
            if self.morpho_markets[i].id == id {
                return Some(i);
            }
        }
        None
    }

    #[inline]
    fn find_morpho_pos_idx(&self, market_idx: u16, borrower: Address) -> Option<usize> {
        for i in 0..self.morpho_pos_count {
            if self.morpho_positions[i].market_idx == market_idx && self.morpho_positions[i].borrower == borrower {
                return Some(i);
            }
        }
        None
    }

    /// Scans all watched Morpho Blue, Aave V3, and Compound V3 positions at current state
    /// (Top-Of-Block liquidations) and routes profitable candidates through `PoolGraph`.
    /// Returns the number of profitable candidates written into `out`, sorted by gross WETH profit.
    pub fn scan_tob<M: VenueMath>(&self, graph: &PoolGraph, math: &M, base_fee_wei: u128, out: &mut Vec<LiquidationCandidate>) -> usize {
        out.clear();
        self.scan_inner(graph, math, base_fee_wei, None, out);
        out.sort_by(|a, b| b.estimated_gross_weth.cmp(&a.estimated_gross_weth));
        if out.len() > MAX_LIQ_CANDIDATES {
            out.truncate(MAX_LIQ_CANDIDATES);
        }
        out.len()
    }

    /// Evaluates a pending mempool oracle update BEFORE block inclusion to find positions that
    /// cross HF < 1.0 immediately after the oracle tx executes, returning candidates for atomic
    /// `[oracle_tx, flash_liquidate_tx]` backrun bundles.
    pub fn scan_oracle_backrun<M: VenueMath>(
        &self,
        update: &OracleUpdate,
        graph: &PoolGraph,
        math: &M,
        base_fee_wei: u128,
        out: &mut Vec<LiquidationCandidate>,
    ) -> usize {
        out.clear();
        self.scan_inner(graph, math, base_fee_wei, Some(update), out);
        out.sort_by(|a, b| b.estimated_gross_weth.cmp(&a.estimated_gross_weth));
        if out.len() > MAX_LIQ_CANDIDATES {
            out.truncate(MAX_LIQ_CANDIDATES);
        }
        out.len()
    }

    fn scan_inner<M: VenueMath>(
        &self,
        graph: &PoolGraph,
        math: &M,
        base_fee_wei: u128,
        oracle_upd: Option<&OracleUpdate>,
        out: &mut Vec<LiquidationCandidate>,
    ) {
        let trig_hash = oracle_upd.map(|u| u.tx_hash);

        // 1. Morpho Blue positions
        for i in 0..self.morpho_pos_count {
            let pos = &self.morpho_positions[i];
            let midx = pos.market_idx as usize;
            if !pos.active || midx >= self.morpho_market_count {
                continue;
            }
            let market = &self.morpho_markets[midx];
            let price_override = oracle_upd.and_then(|u| {
                if u.new_answer > 0
                    && u.old_answer > 0
                    && (u.asset == market.collateral_token || u.asset == market.loan_token)
                    && !market.oracle_price_e36.is_zero()
                {
                    if u.asset == market.collateral_token {
                        Some(market.oracle_price_e36.saturating_mul(U256::from(u.new_answer)) / U256::from(u.old_answer))
                    } else {
                        Some(market.oracle_price_e36.saturating_mul(U256::from(u.old_answer)) / U256::from(u.new_answer))
                    }
                } else {
                    None
                }
            });
            if oracle_upd.is_some() && price_override.is_none() {
                continue;
            }
            let Some(plan) = morpho::evaluate_position(pos.market_idx, market, pos, price_override) else {
                continue;
            };
            if let Some(cand) = self.route_and_price(
                graph,
                math,
                base_fee_wei,
                LiquidationProtocol::MorphoBlue,
                plan.collateral_token,
                plan.loan_token,
                plan.seized_assets,
                plan.repaid_assets,
                380_000,
                LiquidationPayload::Morpho { market: *market, borrower: plan.borrower, seized_assets: plan.seized_assets, repaid_shares: plan.repaid_shares },
                trig_hash,
            ) {
                out.push(cand);
            }
        }

        // 2. Aave V3 positions
        for i in 0..self.aave_pos_count {
            let pos = &self.aave_positions[i];
            if !pos.active {
                continue;
            }
            let (c_ov, d_ov) = match oracle_upd {
                Some(u) if u.new_answer > 0 && u.decimals == 8 => {
                    if u.asset == pos.collateral_asset {
                        (Some(u.new_answer), None)
                    } else if u.asset == pos.debt_asset {
                        (None, Some(u.new_answer))
                    } else {
                        continue;
                    }
                }
                Some(_) => continue,
                None => (None, None),
            };
            let Some(plan) = aave_v3::evaluate_position(pos, c_ov, d_ov) else {
                continue;
            };
            if let Some(cand) = self.route_and_price(
                graph,
                math,
                base_fee_wei,
                LiquidationProtocol::AaveV3,
                plan.collateral_asset,
                plan.debt_asset,
                plan.expected_seized_collateral,
                plan.debt_to_cover,
                520_000,
                LiquidationPayload::AaveV3 {
                    flash_source: FlashSource::MorphoBlue,
                    collateral_asset: plan.collateral_asset,
                    debt_asset: plan.debt_asset,
                    borrower: plan.borrower,
                    debt_to_cover: plan.debt_to_cover,
                },
                trig_hash,
            ) {
                out.push(cand);
            }
        }

        // 3. Compound V3 (Comet) reserve buys + absorbs
        for i in 0..self.comet_slot_count {
            let slot = &self.comet_slots[i];
            if !slot.active {
                continue;
            }
            let (c_ov, b_ov) = match oracle_upd {
                Some(u) if u.new_answer > 0 && u.decimals == 8 => {
                    if u.asset == slot.collateral_asset {
                        (Some(u.new_answer), None)
                    } else if u.asset == slot.base_asset {
                        (None, Some(u.new_answer))
                    } else {
                        continue;
                    }
                }
                Some(_) => continue,
                None => (None, None),
            };
            let mut best_comet: Option<LiquidationCandidate> = None;
            for &frac_bps in &compound_v3::COMET_FRACTION_BPS {
                let Some(plan) = compound_v3::evaluate_slot_scaled(slot, c_ov, b_ov, frac_bps) else {
                    continue;
                };
                let min_coll = plan.expected_collateral_out.saturating_mul(U256::from(995u64)) / U256::from(1000u64);
                if let Some(cand) = self.route_and_price(
                    graph,
                    math,
                    base_fee_wei,
                    LiquidationProtocol::CompoundV3,
                    plan.collateral_asset,
                    plan.base_asset,
                    plan.expected_collateral_out,
                    plan.base_amount,
                    620_000,
                    LiquidationPayload::CompoundV3 {
                        flash_source: FlashSource::MorphoBlue,
                        comet: plan.comet,
                        collateral_asset: plan.collateral_asset,
                        base_asset: plan.base_asset,
                        absorb_borrower: plan.absorb_borrower,
                        base_amount: plan.base_amount,
                        min_collateral_amount: min_coll,
                    },
                    trig_hash,
                ) {
                    if best_comet.map_or(true, |b| cand.estimated_gross_weth > b.estimated_gross_weth) {
                        best_comet = Some(cand);
                    }
                }
            }
            if let Some(cand) = best_comet {
                out.push(cand);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn route_and_price<M: VenueMath>(
        &self,
        graph: &PoolGraph,
        math: &M,
        base_fee_wei: u128,
        protocol: LiquidationProtocol,
        collateral_token: Address,
        debt_token: Address,
        seized_amount: U256,
        debt_owed: U256,
        est_gas: u64,
        payload: LiquidationPayload,
        triggered_by_oracle: Option<B256>,
    ) -> Option<LiquidationCandidate> {
        let (swap_steps, swap_len, debt_out) = find_best_swap_route(graph, math, collateral_token, debt_token, seized_amount)?;
        if debt_out <= debt_owed {
            return None;
        }
        let surplus_debt = debt_out - debt_owed;
        let (profit_steps, profit_len, gross_weth) = if debt_token == addrs::WETH {
            ([SwapStep::default(); MAX_LIQ_SWAP_STEPS], 0usize, surplus_debt)
        } else {
            let (ps, pl, wout) = find_best_swap_route(graph, math, debt_token, addrs::WETH, surplus_debt)?;
            (ps, pl, wout)
        };
        let gross_weth_u128 = u128::try_from(gross_weth).unwrap_or(u128::MAX);
        let gas_cost = base_fee_wei.saturating_mul(est_gas as u128);
        if gross_weth_u128 <= gas_cost {
            return None;
        }
        Some(LiquidationCandidate {
            protocol,
            primary_pool: swap_steps[0].pool,
            collateral_token,
            debt_token,
            estimated_gross_weth: gross_weth_u128,
            estimated_gas: est_gas,
            swap_steps,
            swap_len,
            profit_steps,
            profit_len,
            payload,
            triggered_by_oracle,
        })
    }
}

/// Finds the highest-output 1-hop or 2-hop swap path from `token_in` to `token_out` in `PoolGraph`.
/// Zero heap allocation.
pub fn find_best_swap_route<M: VenueMath>(
    graph: &PoolGraph,
    math: &M,
    token_in: Address,
    token_out: Address,
    amount_in: U256,
) -> Option<([SwapStep; MAX_LIQ_SWAP_STEPS], usize, U256)> {
    if amount_in.is_zero() || token_in == token_out {
        return None;
    }
    let tid_in = graph.find_token(token_in)?;
    let tid_out = graph.find_token(token_out)?;

    let mut best_out = U256::ZERO;
    let mut best_steps = [SwapStep::default(); MAX_LIQ_SWAP_STEPS];
    let mut best_len = 0usize;

    // 1-hop direct edges
    for &ei in graph.outgoing_edges(tid_in) {
        let e = &graph.edges[ei as usize];
        if !e.active || e.to_token != tid_out {
            continue;
        }
        let pool = graph.pool(e.pool_id);
        if !pool.active {
            continue;
        }
        let out = math.quote(pool, e, amount_in);
        if out > best_out {
            best_out = out;
            best_steps[0] = make_step(graph, e);
            best_len = 1;
        }
    }

    // 2-hop via intermediate hubs: keep the best first-hop pool per distinct intermediate token
    // that has an active edge to `tid_out`. Comparing per intermediate token avoids cross-decimal
    // eviction (e.g., 18-dec tokens evicting 6-dec USDC/USDT or 8-dec WBTC/cbBTC).
    let mut first_hops: [(TokenId, u16, U256); 32] = [(TokenId(0), 0, U256::ZERO); 32];
    let mut fh_count = 0usize;
    for &ei in graph.outgoing_edges(tid_in) {
        let e = &graph.edges[ei as usize];
        if !e.active || e.to_token == tid_out || e.to_token == tid_in {
            continue;
        }
        let mut can_reach = false;
        for &ei2 in graph.outgoing_edges(e.to_token) {
            let e2 = &graph.edges[ei2 as usize];
            if e2.active && e2.to_token == tid_out && e2.pool_id != e.pool_id && graph.pool(e2.pool_id).active {
                can_reach = true;
                break;
            }
        }
        if !can_reach {
            continue;
        }
        let pool = graph.pool(e.pool_id);
        if !pool.active {
            continue;
        }
        let mid_out = math.quote(pool, e, amount_in);
        if mid_out.is_zero() {
            continue;
        }
        let mut existing = None;
        for k in 0..fh_count {
            if first_hops[k].0 == e.to_token {
                existing = Some(k);
                break;
            }
        }
        if let Some(k) = existing {
            if mid_out > first_hops[k].2 {
                first_hops[k] = (e.to_token, ei, mid_out);
            }
        } else if fh_count < first_hops.len() {
            first_hops[fh_count] = (e.to_token, ei, mid_out);
            fh_count += 1;
        }
    }

    for &(_mid_tok, ei1, mid_out) in &first_hops[..fh_count] {
        let e1 = &graph.edges[ei1 as usize];
        for &ei2 in graph.outgoing_edges(e1.to_token) {
            let e2 = &graph.edges[ei2 as usize];
            if !e2.active || e2.to_token != tid_out || e2.pool_id == e1.pool_id {
                continue;
            }
            let pool2 = graph.pool(e2.pool_id);
            if !pool2.active {
                continue;
            }
            let final_out = math.quote(pool2, e2, mid_out);
            if final_out > best_out {
                best_out = final_out;
                best_steps[0] = make_step(graph, e1);
                best_steps[1] = make_step(graph, e2);
                best_len = 2;
            }
        }
    }

    (best_len > 0 && !best_out.is_zero()).then_some((best_steps, best_len, best_out))
}

/// Summary returned by cold-path RPC borrower & market discovery.
#[derive(Clone, Debug, Default)]
pub struct DiscoveryReport {
    pub head_block: u64,
    pub lookback_blocks: u64,
    pub oracle_feeds_refreshed: usize,
    pub aave_logs_scanned: usize,
    pub aave_borrowers_checked: usize,
    pub aave_positions_loaded: usize,
    pub morpho_markets_refreshed: usize,
    pub morpho_logs_scanned: usize,
    pub morpho_borrowers_checked: usize,
    pub morpho_positions_loaded: usize,
    pub comet_logs_scanned: usize,
    pub comet_borrowers_checked: usize,
    pub comet_active_borrowers: usize,
    pub comet_absorbable_found: usize,
    pub comet_reserves_refreshed: usize,
    pub min_aave_hf_wad: Option<u128>,
    pub min_morpho_hf_wad: Option<u128>,
    pub errors: Vec<String>,
}

/// Internal payload produced by async RPC discovery before applying to LiquidationEngine.
#[derive(Default)]
struct FetchedDiscovery {
    oracle_answers: Vec<(usize, u128)>,
    morpho_market_updates: Vec<(usize, u128, u128, U256)>,
    comet_slot_updates: Vec<(usize, u128, Address, u128)>,
    aave_positions: Vec<AavePosition>,
    morpho_positions: Vec<MorphoPosition>,
    aave_logs_scanned: usize,
    aave_borrowers_checked: usize,
    morpho_logs_scanned: usize,
    morpho_borrowers_checked: usize,
    comet_logs_scanned: usize,
    comet_borrowers_checked: usize,
    comet_active_borrowers: usize,
    errors: Vec<String>,
}

const DISCOVERY_LOG_CHUNK_BLOCKS: u64 = 5_000;
const DISCOVERY_RPC_BATCH_SIZE: usize = 128;
const DISCOVERY_RPC_CONCURRENCY: usize = 4;
const DISCOVERY_AAVE_MAX_HF_WAD: u128 = 1_350_000_000_000_000_000; // 1.35e18
const DISCOVERY_MAX_USERS_CHECKED: usize = 2_000;

#[inline]
fn indexed_topic(topic0: [u8; 32], topics: &[[u8; 32]], idx_from_1: usize) -> Option<[u8; 32]> {
    if topics.first().copied() == Some(topic0) { topics.get(idx_from_1).copied() } else { topics.get(idx_from_1.checked_sub(1)?).copied() }
}

#[inline]
fn read_u128_word(data: &[u8], word_idx: usize) -> Option<u128> {
    let start = word_idx.checked_mul(32)?;
    let slice = data.get(start..start.checked_add(32)?)?;
    // Saturate if upper 128 bits are non-zero.
    if slice[..16].iter().any(|&b| b != 0) {
        return Some(u128::MAX);
    }
    Some(u128::from_be_bytes(slice[16..32].try_into().ok()?))
}

fn hex_call_addr(sel: [u8; 4], addr: Address) -> String {
    let mut cd = [0u8; 36];
    cd[..4].copy_from_slice(&sel);
    cd[16..36].copy_from_slice(addr.as_slice());
    format!("0x{}", alloy_primitives::hex::encode(cd))
}

fn hex_call_two_addr(sel: [u8; 4], a: Address, b: Address) -> String {
    let mut cd = [0u8; 68];
    cd[..4].copy_from_slice(&sel);
    cd[16..36].copy_from_slice(a.as_slice());
    cd[48..68].copy_from_slice(b.as_slice());
    format!("0x{}", alloy_primitives::hex::encode(cd))
}

fn hex_call_b32(sel: [u8; 4], id: B256) -> String {
    let mut cd = [0u8; 36];
    cd[..4].copy_from_slice(&sel);
    cd[4..36].copy_from_slice(id.as_slice());
    format!("0x{}", alloy_primitives::hex::encode(cd))
}

fn hex_call_b32_addr(sel: [u8; 4], id: B256, addr: Address) -> String {
    let mut cd = [0u8; 68];
    cd[..4].copy_from_slice(&sel);
    cd[4..36].copy_from_slice(id.as_slice());
    cd[48..68].copy_from_slice(addr.as_slice());
    format!("0x{}", alloy_primitives::hex::encode(cd))
}

fn parse_topic_b256(val: &Value) -> Option<B256> {
    let raw = discovery::hex_value(val)?;
    if raw.len() == 32 { Some(B256::from_slice(&raw)) } else { None }
}

fn parse_topic_addr(val: &Value) -> Option<Address> {
    let raw = discovery::hex_value(val)?;
    if raw.len() >= 20 { Some(Address::from_slice(&raw[raw.len() - 20..])) } else { None }
}

fn pow10_u256_local(decimals: u8) -> U256 {
    let mut r = U256::from(1u64);
    for _ in 0..decimals.min(36) {
        r = r.saturating_mul(U256::from(10u64));
    }
    r
}

/// Sends batched JSON-RPC 2.0 requests via reqwest with .no_proxy(), preserving exact input order.
async fn rpc_batch_http(client: &reqwest::Client, url: &str, reqs: Vec<(&'static str, Value)>, errors: &mut Vec<String>) -> Vec<Option<Value>> {
    let total = reqs.len();
    if total == 0 {
        return Vec::new();
    }
    let mut chunks: Vec<(usize, Vec<(&'static str, Value)>)> = Vec::with_capacity(total / DISCOVERY_RPC_BATCH_SIZE + 1);
    let mut it = reqs.into_iter();
    let mut start = 0usize;
    loop {
        let chunk: Vec<_> = it.by_ref().take(DISCOVERY_RPC_BATCH_SIZE).collect();
        if chunk.is_empty() {
            break;
        }
        let len = chunk.len();
        chunks.push((start, chunk));
        start += len;
    }

    let results = stream::iter(chunks)
        .map(|(offset, chunk)| {
            let client = client.clone();
            let url = url.to_string();
            async move {
                let len = chunk.len();
                let payload: Vec<Value> = chunk
                    .into_iter()
                    .enumerate()
                    .map(|(idx, (method, params))| {
                        json!({
                            "jsonrpc": "2.0",
                            "id": idx,
                            "method": method,
                            "params": params,
                        })
                    })
                    .collect();

                let resp = match client.post(&url).json(&payload).send().await {
                    Ok(r) => r,
                    Err(e) => {
                        return (offset, vec![None; len], Some(format!("http batch failed: {e}")));
                    }
                };
                if !resp.status().is_success() {
                    let st = resp.status();
                    return (offset, vec![None; len], Some(format!("http status {st}")));
                }
                let body: Value = match resp.json().await {
                    Ok(v) => v,
                    Err(e) => {
                        return (offset, vec![None; len], Some(format!("json decode failed: {e}")));
                    }
                };
                let mut out = vec![None; len];
                if let Some(arr) = body.as_array() {
                    for item in arr {
                        let Some(id) = item.get("id").and_then(Value::as_u64) else { continue };
                        let id = id as usize;
                        if id < len && item.get("error").is_none() {
                            out[id] = item.get("result").cloned();
                        }
                    }
                }
                (offset, out, None)
            }
        })
        .buffer_unordered(DISCOVERY_RPC_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;

    let mut out = vec![None; total];
    for (offset, vals, err) in results {
        if let Some(e) = err {
            if errors.len() < 16 {
                errors.push(e);
            }
        }
        for (k, v) in vals.into_iter().enumerate() {
            if offset + k < total {
                out[offset + k] = v;
            }
        }
    }
    out
}

async fn discover_borrowers_async(
    url: String,
    head_block: u64,
    lookback_blocks: u64,
    oracle_feeds: Vec<OracleFeed>,
    mut morpho_markets: Vec<MorphoMarket>,
    comet_slots: Vec<CometCollateralSlot>,
) -> Result<FetchedDiscovery, String> {
    let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(30)).build().map_err(|e| format!("reqwest client build failed: {e}"))?;

    let mut out = FetchedDiscovery::default();
    let tag = format!("0x{head_block:x}");

    // ── Phase 1: Single batched state bootstrap ─────────────────────────────────
    // Chainlink latestRoundData + Comet reserves + Morpho market(id) & oracle.price()
    // + Aave reserve configs & oracle prices.
    let mut init_reqs: Vec<(&'static str, Value)> = Vec::new();
    // (kind, idx): 0=oracle, 1=comet_reserves, 2=morpho_market, 3=morpho_price, 4=aave_cfg, 5=aave_price
    let mut init_map: Vec<(u8, usize)> = Vec::new();

    for (i, f) in oracle_feeds.iter().enumerate() {
        if matches!(f.protocol, OracleProtocol::ChainlinkOcr2 | OracleProtocol::ChainlinkOcr1) && f.proxy != Address::ZERO {
            init_reqs.push(("eth_call", json!([{ "to": f.proxy, "data": "0xfeaf968c" }, tag])));
            init_map.push((0, i));
        }
    }
    for (i, s) in comet_slots.iter().enumerate() {
        if s.active && s.comet != Address::ZERO {
            let cd = hex_call_addr(compound_v3::SEL_GET_COLLATERAL_RESERVES, s.collateral_asset);
            init_reqs.push(("eth_call", json!([{ "to": s.comet, "data": cd }, tag])));
            init_map.push((1, i));
        }
    }
    for (i, m) in morpho_markets.iter().enumerate() {
        if !m.id.is_zero() {
            let cd = hex_call_b32(morpho::SEL_MARKET, m.id);
            init_reqs.push(("eth_call", json!([{ "to": MORPHO_BLUE, "data": cd }, tag])));
            init_map.push((2, i));
        }
        if m.oracle != Address::ZERO {
            init_reqs.push(("eth_call", json!([{ "to": m.oracle, "data": "0xa035b1fe" }, tag])));
            init_map.push((3, i));
        }
    }
    for (i, &(asset, _, _, _)) in aave_v3::AAVE_TOP_RESERVES.iter().enumerate() {
        let cfg_cd = hex_call_addr(aave_v3::SEL_GET_RESERVE_CONFIG_DATA, asset);
        init_reqs.push(("eth_call", json!([{ "to": aave_v3::AAVE_V3_PROTOCOL_DATA_PROVIDER, "data": cfg_cd }, tag])));
        init_map.push((4, i));

        let px_cd = hex_call_addr(aave_v3::SEL_GET_ASSET_PRICE, asset);
        init_reqs.push(("eth_call", json!([{ "to": AAVE_V3_ORACLE, "data": px_cd }, tag])));
        init_map.push((5, i));
    }

    let init_resps = rpc_batch_http(&client, &url, init_reqs, &mut out.errors).await;

    let mut morpho_tba = vec![0u128; morpho_markets.len()];
    let mut morpho_tbs = vec![0u128; morpho_markets.len()];
    let mut morpho_px = vec![U256::ZERO; morpho_markets.len()];
    let mut comet_reserves = vec![0u128; comet_slots.len()];

    // Reserve metadata for Aave V3 top reserves: (asset, decimals, liq_thresh_bps, liq_bonus_bps, price_e8)
    let mut aave_reserves: Vec<(Address, u8, u16, u16, u128)> = aave_v3::AAVE_TOP_RESERVES.iter().map(|&(a, d, lt, lb)| (a, d, lt, lb, 0u128)).collect();

    for ((kind, idx), resp_opt) in init_map.into_iter().zip(init_resps) {
        let Some(val) = resp_opt else { continue };
        let Some(raw) = discovery::hex_value(&val) else { continue };
        match kind {
            0 => {
                if raw.len() >= 64 && (raw[32] & 0x80) == 0 {
                    let ans = u128::from_be_bytes(raw[48..64].try_into().unwrap_or([0u8; 16]));
                    if ans > 0 {
                        out.oracle_answers.push((idx, ans));
                    }
                }
            }
            1 => {
                if raw.len() >= 32 {
                    comet_reserves[idx] = u128::from_be_bytes(raw[16..32].try_into().unwrap_or([0u8; 16]));
                }
            }
            2 => {
                if raw.len() >= 128 {
                    morpho_tba[idx] = u128::from_be_bytes(raw[80..96].try_into().unwrap_or([0u8; 16]));
                    morpho_tbs[idx] = u128::from_be_bytes(raw[112..128].try_into().unwrap_or([0u8; 16]));
                }
            }
            3 => {
                if raw.len() >= 32 {
                    morpho_px[idx] = U256::from_be_slice(&raw[..32]);
                }
            }
            4 => {
                if raw.len() >= 128 {
                    let dec = U256::from_be_slice(&raw[..32]).saturating_to::<u8>();
                    let lt = U256::from_be_slice(&raw[64..96]).saturating_to::<u16>();
                    let lb = U256::from_be_slice(&raw[96..128]).saturating_to::<u16>();
                    if dec > 0 {
                        aave_reserves[idx].1 = dec;
                    }
                    if lt > 0 {
                        aave_reserves[idx].2 = lt;
                    }
                    if lb > 10_000 {
                        aave_reserves[idx].3 = lb;
                    }
                }
            }
            5 => {
                if raw.len() >= 32 {
                    aave_reserves[idx].4 = U256::from_be_slice(&raw[..32]).saturating_to::<u128>();
                }
            }
            _ => {}
        }
    }

    for i in 0..morpho_markets.len() {
        morpho_markets[i].total_borrow_assets = morpho_tba[i];
        morpho_markets[i].total_borrow_shares = morpho_tbs[i];
        morpho_markets[i].oracle_price_e36 = morpho_px[i];
        out.morpho_market_updates.push((i, morpho_tba[i], morpho_tbs[i], morpho_px[i]));
    }

    // ── Phase 2: Chunked eth_getLogs across lookback_blocks (5,000-block chunks) ──
    let from_block = head_block.saturating_sub(lookback_blocks);
    let mut watched_comets: Vec<Address> = Vec::new();
    for s in &comet_slots {
        if s.active && s.comet != Address::ZERO && !watched_comets.contains(&s.comet) {
            watched_comets.push(s.comet);
        }
    }
    if !watched_comets.contains(&COMET_USDC) {
        watched_comets.push(COMET_USDC);
    }
    if !watched_comets.contains(&COMET_WETH) {
        watched_comets.push(COMET_WETH);
    }

    let mut morpho_id_to_idx: HashMap<B256, u16> = HashMap::new();
    let mut watched_morpho_ids: Vec<String> = Vec::new();
    for (i, m) in morpho_markets.iter().enumerate() {
        if !m.id.is_zero() {
            morpho_id_to_idx.insert(m.id, i as u16);
            watched_morpho_ids.push(format!("{:#x}", m.id));
        }
    }

    let aave_topic = format!("{:#x}", aave_v3::TOPIC_BORROW);
    let morpho_topic = format!("{:#x}", morpho::TOPIC_BORROW);
    let comet_topic = format!("{:#x}", compound_v3::TOPIC_WITHDRAW);

    let mut log_reqs: Vec<(&'static str, Value)> = Vec::new();
    // (kind, comet_idx): 0 = Aave Borrow, 1 = Morpho Borrow, 2 = Comet Withdraw
    let mut log_map: Vec<(u8, usize)> = Vec::new();

    let mut cur = from_block;
    while cur <= head_block {
        let end = cur.saturating_add(DISCOVERY_LOG_CHUNK_BLOCKS.saturating_sub(1)).min(head_block);
        let fb = format!("0x{cur:x}");
        let tb = format!("0x{end:x}");

        log_reqs.push((
            "eth_getLogs",
            json!([{
                "address": AAVE_V3_POOL,
                "fromBlock": fb,
                "toBlock": tb,
                "topics": [aave_topic],
            }]),
        ));
        log_map.push((0, 0));

        if !watched_morpho_ids.is_empty() {
            log_reqs.push((
                "eth_getLogs",
                json!([{
                    "address": MORPHO_BLUE,
                    "fromBlock": fb,
                    "toBlock": tb,
                    "topics": [morpho_topic, watched_morpho_ids],
                }]),
            ));
            log_map.push((1, 0));
        }

        for (ci, &comet_addr) in watched_comets.iter().enumerate() {
            log_reqs.push((
                "eth_getLogs",
                json!([{
                    "address": comet_addr,
                    "fromBlock": fb,
                    "toBlock": tb,
                    "topics": [comet_topic],
                }]),
            ));
            log_map.push((2, ci));
        }

        if end == head_block {
            break;
        }
        cur = end.saturating_add(1);
    }

    let log_resps = rpc_batch_http(&client, &url, log_reqs, &mut out.errors).await;

    let mut aave_users_ordered: Vec<Address> = Vec::new();
    let mut aave_seen: HashSet<Address> = HashSet::new();
    let mut morpho_pairs_ordered: Vec<(u16, Address)> = Vec::new();
    let mut morpho_seen: HashSet<(u16, Address)> = HashSet::new();
    let mut comet_users: Vec<Vec<Address>> = vec![Vec::new(); watched_comets.len()];
    let mut comet_seen: Vec<HashSet<Address>> = vec![HashSet::new(); watched_comets.len()];

    // Iterate newest chunks first so our cap always keeps the most recently active borrowers.
    for ((kind, ci), resp_opt) in log_map.into_iter().zip(log_resps).rev() {
        let Some(logs) = resp_opt.and_then(|v| v.as_array().cloned()) else { continue };
        match kind {
            0 => {
                out.aave_logs_scanned += logs.len();
                for l in logs.iter().rev() {
                    let Some(topics) = l.get("topics").and_then(Value::as_array) else { continue };
                    // Borrow(address indexed reserve, address user, address indexed onBehalfOf, ...)
                    if topics.len() >= 3 {
                        if let Some(user) = parse_topic_addr(&topics[2]) {
                            if user != Address::ZERO && aave_seen.insert(user) && aave_users_ordered.len() < DISCOVERY_MAX_USERS_CHECKED {
                                aave_users_ordered.push(user);
                            }
                        }
                    }
                }
            }
            1 => {
                out.morpho_logs_scanned += logs.len();
                for l in logs.iter().rev() {
                    let Some(topics) = l.get("topics").and_then(Value::as_array) else { continue };
                    // Borrow(bytes32 indexed id, address caller, address indexed onBehalf, ...)
                    if topics.len() >= 3 {
                        let Some(mid) = parse_topic_b256(&topics[1]) else { continue };
                        let Some(&midx) = morpho_id_to_idx.get(&mid) else { continue };
                        let Some(user) = parse_topic_addr(&topics[2]) else { continue };
                        if user != Address::ZERO && morpho_seen.insert((midx, user)) && morpho_pairs_ordered.len() < DISCOVERY_MAX_USERS_CHECKED {
                            morpho_pairs_ordered.push((midx, user));
                        }
                    }
                }
            }
            2 => {
                out.comet_logs_scanned += logs.len();
                for l in logs.iter().rev() {
                    let Some(topics) = l.get("topics").and_then(Value::as_array) else { continue };
                    // Withdraw(address indexed src, address indexed to, uint256 amount)
                    if topics.len() >= 2 {
                        if let Some(src) = parse_topic_addr(&topics[1]) {
                            if src != Address::ZERO && comet_seen[ci].insert(src) && comet_users[ci].len() < 512 {
                                comet_users[ci].push(src);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // ── Phase 3: Batch-check Aave accountData + Morpho position + Comet liquidatable/borrow ──
    out.aave_borrowers_checked = aave_users_ordered.len();
    out.morpho_borrowers_checked = morpho_pairs_ordered.len();
    out.comet_borrowers_checked = comet_users.iter().map(Vec::len).sum();

    let mut check_reqs: Vec<(&'static str, Value)> = Vec::new();
    // (kind, idx1, idx2):
    // 0 = Aave getUserAccountData(user)
    // 1 = Morpho position(id, user)
    // 2 = Comet isLiquidatable(user)
    // 3 = Comet borrowBalanceOf(user)
    let mut check_map: Vec<(u8, usize, usize)> = Vec::new();

    for (i, &user) in aave_users_ordered.iter().enumerate() {
        let cd = hex_call_addr(aave_v3::SEL_GET_USER_ACCOUNT_DATA, user);
        check_reqs.push(("eth_call", json!([{ "to": AAVE_V3_POOL, "data": cd }, tag])));
        check_map.push((0, i, 0));
    }
    for (i, &(midx, user)) in morpho_pairs_ordered.iter().enumerate() {
        let mid = morpho_markets[midx as usize].id;
        let cd = hex_call_b32_addr(morpho::SEL_POSITION, mid, user);
        check_reqs.push(("eth_call", json!([{ "to": MORPHO_BLUE, "data": cd }, tag])));
        check_map.push((1, i, 0));
    }
    for (ci, users) in comet_users.iter().enumerate() {
        let comet_addr = watched_comets[ci];
        for (ui, &user) in users.iter().enumerate() {
            let cd_liq = hex_call_addr(compound_v3::SEL_IS_LIQUIDATABLE, user);
            check_reqs.push(("eth_call", json!([{ "to": comet_addr, "data": cd_liq }, tag])));
            check_map.push((2, ci, ui));

            let cd_bal = hex_call_addr(compound_v3::SEL_BORROW_BALANCE_OF, user);
            check_reqs.push(("eth_call", json!([{ "to": comet_addr, "data": cd_bal }, tag])));
            check_map.push((3, ci, ui));
        }
    }

    let check_resps = rpc_batch_http(&client, &url, check_reqs, &mut out.errors).await;

    // Qualifying Aave borrowers: (hf_wad, current_liq_threshold_bps, user)
    let mut aave_risky: Vec<(u128, u16, Address)> = Vec::new();
    // Qualifying Morpho positions: (hf_wad, MorphoPosition)
    let mut morpho_scored: Vec<(u128, MorphoPosition)> = Vec::new();
    // Comet tracking per comet index: (user, is_liquidatable, borrow_balance)
    let mut comet_state: Vec<Vec<(Address, bool, u128)>> = comet_users.iter().map(|u| u.iter().map(|&addr| (addr, false, 0u128)).collect()).collect();

    for ((kind, i1, i2), resp_opt) in check_map.into_iter().zip(check_resps) {
        let Some(val) = resp_opt else { continue };
        let Some(raw) = discovery::hex_value(&val) else { continue };
        match kind {
            0 => {
                if raw.len() >= 192 {
                    let total_debt = U256::from_be_slice(&raw[32..64]);
                    let liq_thresh = U256::from_be_slice(&raw[96..128]).saturating_to::<u16>();
                    let hf = U256::from_be_slice(&raw[160..192]).saturating_to::<u128>();
                    if !total_debt.is_zero() && hf > 0 && hf < DISCOVERY_AAVE_MAX_HF_WAD {
                        aave_risky.push((hf, liq_thresh, aave_users_ordered[i1]));
                    }
                }
            }
            1 => {
                if raw.len() >= 96 {
                    let borrow_shares = u128::from_be_bytes(raw[48..64].try_into().unwrap_or([0u8; 16]));
                    let collateral = u128::from_be_bytes(raw[80..96].try_into().unwrap_or([0u8; 16]));
                    if borrow_shares > 0 && collateral > 0 {
                        let (midx, borrower) = morpho_pairs_ordered[i1];
                        let pos = MorphoPosition { market_idx: midx, borrower, collateral, borrow_shares, active: true };
                        let hf = morpho::position_health_factor_wad(&morpho_markets[midx as usize], &pos);
                        morpho_scored.push((hf, pos));
                    }
                }
            }
            2 => {
                if raw.len() >= 32 && raw[31] != 0 {
                    comet_state[i1][i2].1 = true;
                }
            }
            3 => {
                if raw.len() >= 32 {
                    let bal = U256::from_be_slice(&raw[..32]).saturating_to::<u128>();
                    comet_state[i1][i2].2 = bal;
                }
            }
            _ => {}
        }
    }

    // Sort Morpho positions ascending by HF (riskiest first) and cap to MAX_MORPHO_POSITIONS.
    morpho_scored.sort_unstable_by_key(|&(hf, _)| hf);
    out.morpho_positions = morpho_scored.into_iter().take(MAX_MORPHO_POSITIONS).map(|(_, p)| p).collect();

    // Sort Aave risky borrowers ascending by HF (riskiest first) and hydrate reserves for top 512.
    aave_risky.sort_unstable_by_key(|&(hf, _, _)| hf);
    aave_risky.truncate(MAX_AAVE_POSITIONS);

    // Count active Comet borrowers and collect liquidatable borrowers for collateralBalanceOf.
    let mut comet_liq_users: Vec<(usize, Address)> = Vec::new();
    for (ci, entries) in comet_state.iter().enumerate() {
        for &(user, is_liq, borrow_bal) in entries {
            if borrow_bal > 0 {
                out.comet_active_borrowers += 1;
            }
            if is_liq {
                comet_liq_users.push((ci, user));
            }
        }
    }

    // ── Phase 4: Hydrate Aave top collateral/debt balances + Comet liquidatable collateral ──
    let mut hyd_reqs: Vec<(&'static str, Value)> = Vec::new();
    // (kind, idx1, idx2):
    // 0 = Aave getUserReserveData(asset, user) -> (risky_idx, reserve_idx)
    // 1 = Comet collateralBalanceOf(user, asset) -> (slot_idx, liq_user_idx)
    let mut hyd_map: Vec<(u8, usize, usize)> = Vec::new();

    for (ri, &(_, _, user)) in aave_risky.iter().enumerate() {
        for (ai, &(asset, _, _, _, _)) in aave_reserves.iter().enumerate() {
            let cd = hex_call_two_addr(aave_v3::SEL_GET_USER_RESERVE_DATA, asset, user);
            hyd_reqs.push(("eth_call", json!([{ "to": aave_v3::AAVE_V3_PROTOCOL_DATA_PROVIDER, "data": cd }, tag])));
            hyd_map.push((0, ri, ai));
        }
    }
    for (lui, &(ci, user)) in comet_liq_users.iter().enumerate() {
        let comet_addr = watched_comets[ci];
        for (si, s) in comet_slots.iter().enumerate() {
            if s.active && s.comet == comet_addr {
                let cd = hex_call_two_addr(compound_v3::SEL_COLLATERAL_BALANCE_OF, user, s.collateral_asset);
                hyd_reqs.push(("eth_call", json!([{ "to": comet_addr, "data": cd }, tag])));
                hyd_map.push((1, si, lui));
            }
        }
    }

    let hyd_resps = rpc_batch_http(&client, &url, hyd_reqs, &mut out.errors).await;

    // Track best collateral (usd, reserve_idx, balance) and best debt (usd, reserve_idx, balance) per Aave borrower.
    let mut aave_best_coll: Vec<(U256, usize, u128)> = vec![(U256::ZERO, 0, 0); aave_risky.len()];
    let mut aave_best_debt: Vec<(U256, usize, u128)> = vec![(U256::ZERO, 0, 0); aave_risky.len()];
    let mut comet_best_absorb: Vec<(Address, u128)> = vec![(Address::ZERO, 0); comet_slots.len()];

    for ((kind, i1, i2), resp_opt) in hyd_map.into_iter().zip(hyd_resps) {
        let Some(val) = resp_opt else { continue };
        let Some(raw) = discovery::hex_value(&val) else { continue };
        match kind {
            0 => {
                // getUserReserveData -> 9 words:
                // [0] currentATokenBalance, [1] currentStableDebt, [2] currentVariableDebt, [8] usageAsCollateralEnabled
                if raw.len() >= 288 {
                    let (_, dec, _, _, price_e8) = aave_reserves[i2];
                    let scale = pow10_u256_local(dec);
                    let atoken_bal = U256::from_be_slice(&raw[..32]).saturating_to::<u128>();
                    let stable_debt = U256::from_be_slice(&raw[32..64]).saturating_to::<u128>();
                    let var_debt = U256::from_be_slice(&raw[64..96]).saturating_to::<u128>();
                    let usage_as_coll = raw[287] != 0;

                    if usage_as_coll && atoken_bal > 0 {
                        let usd = U256::from(atoken_bal).saturating_mul(U256::from(price_e8.max(1))) / scale;
                        if usd > aave_best_coll[i1].0 {
                            aave_best_coll[i1] = (usd, i2, atoken_bal);
                        }
                    }
                    let total_debt = stable_debt.saturating_add(var_debt);
                    if total_debt > 0 {
                        let usd = U256::from(total_debt).saturating_mul(U256::from(price_e8.max(1))) / scale;
                        if usd > aave_best_debt[i1].0 {
                            aave_best_debt[i1] = (usd, i2, total_debt);
                        }
                    }
                }
            }
            1 => {
                if raw.len() >= 32 {
                    let coll_bal = U256::from_be_slice(&raw[..32]).saturating_to::<u128>();
                    if coll_bal > comet_best_absorb[i1].1 {
                        comet_best_absorb[i1] = (comet_liq_users[i2].1, coll_bal);
                    }
                }
            }
            _ => {}
        }
    }

    for (ri, &(hf_wad, acct_lt, borrower)) in aave_risky.iter().enumerate() {
        let (_, ci, coll_bal) = aave_best_coll[ri];
        let (_, di, debt_bal) = aave_best_debt[ri];
        if coll_bal == 0 || debt_bal == 0 {
            continue;
        }
        let (coll_asset, coll_dec, coll_lt, coll_bonus, coll_px) = aave_reserves[ci];
        let (debt_asset, debt_dec, _, _, debt_px) = aave_reserves[di];
        let liq_threshold_bps = if coll_lt > 0 { coll_lt } else { acct_lt };
        out.aave_positions.push(AavePosition {
            borrower,
            collateral_asset: coll_asset,
            debt_asset,
            collateral_decimals: coll_dec,
            debt_decimals: debt_dec,
            collateral_balance: coll_bal,
            debt_balance: debt_bal,
            collateral_price_e8: coll_px,
            debt_price_e8: debt_px,
            liq_threshold_bps,
            liq_bonus_bps: coll_bonus,
            account_hf_wad: hf_wad,
            active: true,
        });
    }

    for i in 0..comet_slots.len() {
        out.comet_slot_updates.push((i, comet_reserves[i], comet_best_absorb[i].0, comet_best_absorb[i].1));
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{PoolData, PoolEntry, PoolId, UniV2State, VenueKind};
    use crate::venues::ExactVenueMath;
    use alloy_primitives::address;

    fn mock_v2_graph(token_a: Address, token_b: Address, res_a: u128, res_b: u128) -> Box<PoolGraph> {
        let mut g = PoolGraph::new_boxed();
        let ta = g.register_token(token_a, 18);
        let tb = g.register_token(token_b, 18);
        let entry = PoolEntry {
            id: PoolId(0),
            kind: VenueKind::UniV2,
            address: address!("2222222222222222222222222222222222222222"),
            token0: ta,
            token1: tb,
            token0_addr: token_a,
            token1_addr: token_b,
            active: true,
            data: PoolData::UniV2(UniV2State { reserve0: res_a, reserve1: res_b, fee_ppm: 3_000 }),
        };
        g.add_pool(entry);
        g
    }

    #[test]
    fn engine_scans_and_encodes_profitable_morpho_oracle_backrun() {
        let math = ExactVenueMath;
        // Deep wstETH / WETH UniV2 pool at 1 wstETH = 1.15 WETH
        let g = mock_v2_graph(oracle::TOKEN_WSTETH, addrs::WETH, 10_000 * morpho::WAD, 11_500 * morpho::WAD);
        let mut eng = LiquidationEngine::mainnet_default();
        let scale_e36 = U256::from(morpho::WAD) * U256::from(morpho::WAD);
        // Set market 0 (wstETH/WETH 94.5% LLTV) oracle price = 1.15e36 (healthy initially)
        eng.morpho_markets[0].oracle_price_e36 = scale_e36 * U256::from(115u64) / U256::from(100u64);
        eng.morpho_markets[0].total_borrow_assets = 1_000 * morpho::WAD;
        eng.morpho_markets[0].total_borrow_shares = 1_000 * morpho::WAD;
        // Collateral = 10 wstETH -> worth 11.5 WETH -> max_borrow = 10.8675 WETH; debt = 10.6 WETH (healthy at 1.15!)
        eng.upsert_morpho_position(MorphoPosition {
            market_idx: 0,
            borrower: address!("abcdefabcdefabcdefabcdefabcdefabcdefabcd"),
            collateral: 10 * morpho::WAD,
            borrow_shares: 10_600_000_000_000_000_000,
            active: true,
        });

        let mut cands = Vec::new();
        assert_eq!(eng.scan_tob(&g, &math, 1_000_000_000, &mut cands), 0, "healthy before oracle drop");

        // Now a pending Chainlink oracle update drops wstETH by ~4.35% (115 -> 110) -> HF < 1.0!
        let upd = OracleUpdate {
            protocol: OracleProtocol::ChainlinkOcr2,
            feed_addr: address!("716BB759A5f6faCdfF9190197799F0996D569037"),
            proxy_addr: address!("86392dC19c0b719886221c78AB11eb8Cf5c52812"),
            asset: oracle::TOKEN_WSTETH,
            decimals: 18,
            tx_hash: B256::repeat_byte(0x77),
            old_answer: 115 * morpho::WAD / 100,
            new_answer: 110 * morpho::WAD / 100,
            price_delta_bps: -434,
        };
        let n = eng.scan_oracle_backrun(&upd, &g, &math, 1_000_000_000, &mut cands);
        assert_eq!(n, 1, "must detect profitable oracle-backrun Morpho liquidation");
        assert_eq!(cands[0].protocol, LiquidationProtocol::MorphoBlue);
        assert_eq!(cands[0].triggered_by_oracle, Some(B256::repeat_byte(0x77)));
        assert!(cands[0].estimated_gross_weth > 0);
        let cd = cands[0].encode_calldata(U256::from(1u64), 8500);
        assert!(cd.len() > 200, "calldata must encode executeMorphoLiquidation");
    }

    #[test]
    fn upsert_evicts_healthiest_aave_and_morpho_positions_at_512_capacity() {
        let mut eng = LiquidationEngine::mainnet_default();
        assert_eq!(MAX_AAVE_POSITIONS, 512);
        assert_eq!(MAX_MORPHO_POSITIONS, 512);

        // Configure Morpho market 0 so HF is computable (1 wstETH = 1.0 WETH, 94.5% LLTV).
        let scale_e36 = U256::from(morpho::WAD) * U256::from(morpho::WAD);
        eng.morpho_markets[0].oracle_price_e36 = scale_e36;
        eng.morpho_markets[0].total_borrow_assets = 10_000 * morpho::WAD;
        eng.morpho_markets[0].total_borrow_shares = 10_000 * morpho::WAD;

        // Insert 600 Aave positions with HFs from 1.001e18 up to 1.600e18 in scrambled order.
        for i in 0..600u64 {
            let mut addr_bytes = [0u8; 20];
            addr_bytes[12..20].copy_from_slice(&(i + 1).to_be_bytes());
            // Reverse-insert so riskier positions arrive AFTER capacity fills!
            let hf = 1_000_000_000_000_000_000u128 + ((600 - i) as u128) * 1_000_000_000_000_000u128;
            eng.upsert_aave_position(AavePosition {
                borrower: Address::from(addr_bytes),
                collateral_asset: oracle::TOKEN_WETH,
                debt_asset: oracle::TOKEN_USDC,
                collateral_decimals: 18,
                debt_decimals: 6,
                collateral_balance: 10 * aave_v3::WAD,
                debt_balance: 10_000_000_000,
                collateral_price_e8: 2000_0000_0000,
                debt_price_e8: 1_0000_0000,
                liq_threshold_bps: 8400,
                liq_bonus_bps: 10500,
                account_hf_wad: hf,
                active: true,
            });
        }
        assert_eq!(eng.aave_positions().len(), MAX_AAVE_POSITIONS);
        let max_kept_aave_hf = eng.aave_positions().iter().map(aave_v3::position_health_factor_wad).max().unwrap();
        // Lowest 512 HFs are 1.001e18..=1.512e18; any HF > 1.512e18 must have been evicted!
        assert_eq!(max_kept_aave_hf, 1_512_000_000_000_000_000u128);

        // Insert 600 Morpho positions (borrow_shares = 10 WAD, collateral varies from 611 down to 12 WAD).
        for i in 0..600u64 {
            let mut addr_bytes = [0u8; 20];
            addr_bytes[12..20].copy_from_slice(&(i + 10_000).to_be_bytes());
            let coll = ((611 - i) as u128) * morpho::WAD;
            eng.upsert_morpho_position(MorphoPosition {
                market_idx: 0,
                borrower: Address::from(addr_bytes),
                collateral: coll,
                borrow_shares: 10 * morpho::WAD,
                active: true,
            });
        }
        assert_eq!(eng.morpho_positions().len(), MAX_MORPHO_POSITIONS);
        let max_kept_coll = eng.morpho_positions().iter().map(|p| p.collateral).max().unwrap();
        // Lowest 512 collaterals are 12..=523 WAD.
        assert_eq!(max_kept_coll, 523 * morpho::WAD);
    }

    #[test]
    fn apply_block_logs_tracks_morpho_aave_and_comet_incrementally() {
        let mut eng = LiquidationEngine::mainnet_default();
        let market_id = eng.morpho_markets[0].id;
        eng.morpho_markets[0].total_borrow_assets = 100 * morpho::WAD;
        eng.morpho_markets[0].total_borrow_shares = 100 * morpho::WAD;

        let borrower = address!("1111111111111111111111111111111111111111");
        eng.upsert_morpho_position(MorphoPosition { market_idx: 0, borrower, collateral: 10 * morpho::WAD, borrow_shares: 5 * morpho::WAD, active: true });
        eng.upsert_aave_position(AavePosition {
            borrower,
            collateral_asset: oracle::TOKEN_WETH,
            debt_asset: oracle::TOKEN_USDC,
            collateral_decimals: 18,
            debt_decimals: 6,
            collateral_balance: 10 * aave_v3::WAD,
            debt_balance: 10_000_000_000,
            collateral_price_e8: 2000_0000_0000,
            debt_price_e8: 1_0000_0000,
            liq_threshold_bps: 8400,
            liq_bonus_bps: 10500,
            account_hf_wad: 1_500_000_000_000_000_000,
            active: true,
        });

        let mut borrower_topic = [0u8; 32];
        borrower_topic[12..32].copy_from_slice(borrower.as_slice());
        let mut usdc_topic = [0u8; 32];
        usdc_topic[12..32].copy_from_slice(oracle::TOKEN_USDC.as_slice());
        let mut weth_topic = [0u8; 32];
        weth_topic[12..32].copy_from_slice(oracle::TOKEN_WETH.as_slice());

        // 1. Morpho Borrow (+2 WAD assets, +2 WAD shares)
        let mut m_data = vec![0u8; 96];
        m_data[48..64].copy_from_slice(&(2 * morpho::WAD).to_be_bytes());
        m_data[80..96].copy_from_slice(&(2 * morpho::WAD).to_be_bytes());

        // 2. Aave Borrow (+5,000 USDC)
        let mut a_data = vec![0u8; 64];
        a_data[48..64].copy_from_slice(&5_000_000_000u128.to_be_bytes());

        // 3. Comet AbsorbCollateral (+3 WETH into cUSDCv3 reserves)
        let mut c_data = vec![0u8; 64];
        c_data[16..32].copy_from_slice(&(3 * compound_v3::WAD).to_be_bytes());

        let logs = vec![
            (MORPHO_BLUE, morpho::TOPIC_BORROW.0, vec![morpho::TOPIC_BORROW.0, market_id.0, borrower_topic, borrower_topic], m_data),
            (AAVE_V3_POOL, aave_v3::TOPIC_BORROW.0, vec![aave_v3::TOPIC_BORROW.0, usdc_topic, borrower_topic], a_data),
            (
                COMET_USDC,
                compound_v3::TOPIC_ABSORB_COLLATERAL.0,
                vec![compound_v3::TOPIC_ABSORB_COLLATERAL.0, borrower_topic, borrower_topic, weth_topic],
                c_data,
            ),
        ];

        let applied = eng.apply_block_logs(&logs);
        assert_eq!(applied, 3);
        assert_eq!(eng.morpho_markets()[0].total_borrow_assets, 102 * morpho::WAD);
        assert_eq!(eng.morpho_positions()[0].borrow_shares, 7 * morpho::WAD);
        assert_eq!(eng.aave_positions()[0].debt_balance, 15_000_000_000);
        assert_eq!(eng.aave_positions()[0].account_hf_wad, 0);
        assert_eq!(eng.comet_slots()[0].protocol_reserves, 3 * compound_v3::WAD);
    }

    #[test]
    fn two_hop_route_does_not_evict_low_decimal_hub() {
        let math = ExactVenueMath;
        let mut g = PoolGraph::new_boxed();
        let tok_in = Address::repeat_byte(0xA1);
        let tok_out = Address::repeat_byte(0xA2);
        let low_dec_hub = Address::repeat_byte(0xB0);
        let tid_in = g.register_token(tok_in, 18);
        let tid_out = g.register_token(tok_out, 18);
        let tid_low = g.register_token(low_dec_hub, 6);
        let mut next_id = 0u16;
        for i in 0u8..10 {
            let decoy = Address::repeat_byte(0xC0 + i);
            let tid_d = g.register_token(decoy, 18);
            g.add_pool(PoolEntry {
                id: PoolId(next_id),
                kind: VenueKind::UniV2,
                address: Address::repeat_byte(0x10 + i),
                token0: tid_in,
                token1: tid_d,
                token0_addr: tok_in,
                token1_addr: decoy,
                active: true,
                data: PoolData::UniV2(UniV2State {
                    reserve0: 10_000 * 10u128.pow(18),
                    reserve1: 10_000_000_000 * 10u128.pow(18),
                    fee_ppm: 3_000,
                }),
            });
            next_id += 1;
            g.add_pool(PoolEntry {
                id: PoolId(next_id),
                kind: VenueKind::UniV2,
                address: Address::repeat_byte(0x20 + i),
                token0: tid_d,
                token1: tid_out,
                token0_addr: decoy,
                token1_addr: tok_out,
                active: true,
                data: PoolData::UniV2(UniV2State {
                    reserve0: 10_000_000_000 * 10u128.pow(18),
                    reserve1: 1_000 * 10u128.pow(18),
                    fee_ppm: 3_000,
                }),
            });
            next_id += 1;
        }
        g.add_pool(PoolEntry {
            id: PoolId(next_id),
            kind: VenueKind::UniV2,
            address: Address::repeat_byte(0x31),
            token0: tid_in,
            token1: tid_low,
            token0_addr: tok_in,
            token1_addr: low_dec_hub,
            active: true,
            data: PoolData::UniV2(UniV2State {
                reserve0: 10_000 * 10u128.pow(18),
                reserve1: 10_000_000 * 10u128.pow(6),
                fee_ppm: 3_000,
            }),
        });
        next_id += 1;
        g.add_pool(PoolEntry {
            id: PoolId(next_id),
            kind: VenueKind::UniV2,
            address: Address::repeat_byte(0x32),
            token0: tid_low,
            token1: tid_out,
            token0_addr: low_dec_hub,
            token1_addr: tok_out,
            active: true,
            data: PoolData::UniV2(UniV2State {
                reserve0: 10_000_000 * 10u128.pow(6),
                reserve1: 50_000 * 10u128.pow(18),
                fee_ppm: 3_000,
            }),
        });
        let (steps, len, out) = find_best_swap_route(&g, &math, tok_in, tok_out, U256::from(10u128.pow(18)))
            .expect("expected 2-hop route via 6-dec hub");
        assert_eq!(len, 2);
        assert_eq!(steps[0].token_out, low_dec_hub);
        assert!(out > U256::from(4u128 * 10u128.pow(18)), "expected ~4.97e18 out, got {out}");
    }

    #[test]
    #[ignore]
    fn live_rpc_discover_borrowers_smoke() {
        let rpc_url = std::env::var("MEV_LIVE_RPC_URL").expect("set MEV_LIVE_RPC_URL to run live discovery smoke test");
        let lookback: u64 = std::env::var("MEV_LIVE_LOOKBACK").ok().and_then(|s| s.parse().ok()).unwrap_or(20_000);

        // Fetch current head block using no_proxy reqwest.
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let head: u64 = rt.block_on(async {
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let v: Value =
                client.post(&rpc_url).json(&json!({"jsonrpc":"2.0","id":1,"method":"eth_blockNumber","params":[]})).send().await.unwrap().json().await.unwrap();
            let s = v["result"].as_str().unwrap().trim_start_matches("0x");
            u64::from_str_radix(s, 16).unwrap()
        });

        let mut eng = LiquidationEngine::mainnet_default();
        let rep = eng.discover_borrowers_from_rpc(&rpc_url, head, lookback);
        eprintln!("DISCOVERY REPORT: {rep:#?}");

        assert!(rep.errors.is_empty(), "unexpected RPC errors: {:?}", rep.errors);
        assert!(rep.oracle_feeds_refreshed >= 10, "expected >=10 Chainlink feeds refreshed");
        assert!(rep.morpho_markets_refreshed >= 7, "expected >=7 Morpho markets refreshed");
        assert!(
            rep.aave_positions_loaded + rep.morpho_positions_loaded >= 50,
            "expected >=50 real borrowers across Aave + Morpho, got aave={} morpho={}",
            rep.aave_positions_loaded,
            rep.morpho_positions_loaded
        );
        assert!(rep.aave_positions_loaded > 0, "expected real Aave V3 borrowers");
        assert!(rep.morpho_positions_loaded > 0, "expected real Morpho Blue borrowers");
        assert!(rep.comet_borrowers_checked > 0, "expected Compound V3 Withdraw borrowers scanned");

        // Verify valid non-zero HFs on loaded positions.
        for p in eng.aave_positions() {
            let hf = aave_v3::position_health_factor_wad(p);
            assert!(hf > 0 && hf < DISCOVERY_AAVE_MAX_HF_WAD, "invalid Aave HF {hf}");
        }
        let mut morpho_valid_hf = 0usize;
        for p in eng.morpho_positions() {
            let m = &eng.morpho_markets()[p.market_idx as usize];
            let hf = morpho::position_health_factor_wad(m, p);
            if hf > 0 && hf < u128::MAX {
                morpho_valid_hf += 1;
            }
        }
        assert!(morpho_valid_hf > 0, "expected Morpho positions with valid non-zero HF");
    }
}
