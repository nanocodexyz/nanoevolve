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
use crate::types::{FlashSource, SwapStep};
use crate::venues::encode::make_step;
use alloy_primitives::{Address, B256, Bytes, U256};
use serde_json::json;

pub use aave_v3::{AAVE_V3_ORACLE, AAVE_V3_POOL, AaveLiqPlan, AavePosition};
pub use compound_v3::{COMET_USDC, COMET_USDT, COMET_WETH, CometCollateralSlot, CometLiqPlan};
pub use morpho::{MORPHO_BLUE, MorphoLiqPlan, MorphoMarket, MorphoPosition};
pub use oracle::{OracleFeed, OracleProtocol, OracleUpdate, OracleWatcher};

pub const MAX_MORPHO_MARKETS: usize = 32;
pub const MAX_MORPHO_POSITIONS: usize = 128;
pub const MAX_AAVE_POSITIONS: usize = 128;
pub const MAX_COMET_SLOTS: usize = 32;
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
            LiquidationPayload::Morpho {
                market,
                borrower,
                seized_assets,
                repaid_shares,
            } => {
                // Morpho requires exactly one of seized_assets or repaid_shares to be non-zero.
                let (s_amt, r_sh) = if !repaid_shares.is_zero() {
                    (U256::ZERO, repaid_shares)
                } else {
                    (seized_assets, U256::ZERO)
                };
                morpho::encode_execute_morpho_liquidation(
                    &market, borrower, s_amt, r_sh, min_profit, bid_bps, swap, profit,
                )
            }
            LiquidationPayload::AaveV3 {
                flash_source,
                collateral_asset,
                debt_asset,
                borrower,
                debt_to_cover,
            } => aave_v3::encode_execute_aave_v3_liquidation(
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
            LiquidationPayload::CompoundV3 {
                flash_source,
                comet,
                collateral_asset,
                base_asset,
                absorb_borrower,
                base_amount,
                min_collateral_amount,
            } => {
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
pub struct LiquidationEngine {
    pub oracle: OracleWatcher,
    morpho_markets: [MorphoMarket; MAX_MORPHO_MARKETS],
    morpho_market_count: usize,
    morpho_positions: [MorphoPosition; MAX_MORPHO_POSITIONS],
    morpho_pos_count: usize,
    aave_positions: [AavePosition; MAX_AAVE_POSITIONS],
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
            morpho_positions: [MorphoPosition::default(); MAX_MORPHO_POSITIONS],
            morpho_pos_count: 0,
            aave_positions: [AavePosition::default(); MAX_AAVE_POSITIONS],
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
        for i in 0..self.morpho_pos_count {
            if self.morpho_positions[i].market_idx == pos.market_idx
                && self.morpho_positions[i].borrower == pos.borrower
            {
                self.morpho_positions[i] = pos;
                return true;
            }
        }
        if self.morpho_pos_count >= MAX_MORPHO_POSITIONS {
            return false;
        }
        self.morpho_positions[self.morpho_pos_count] = pos;
        self.morpho_pos_count += 1;
        true
    }

    pub fn upsert_aave_position(&mut self, pos: AavePosition) -> bool {
        for i in 0..self.aave_pos_count {
            if self.aave_positions[i].borrower == pos.borrower
                && self.aave_positions[i].collateral_asset == pos.collateral_asset
                && self.aave_positions[i].debt_asset == pos.debt_asset
            {
                self.aave_positions[i] = pos;
                return true;
            }
        }
        if self.aave_pos_count >= MAX_AAVE_POSITIONS {
            return false;
        }
        self.aave_positions[self.aave_pos_count] = pos;
        self.aave_pos_count += 1;
        true
    }

    pub fn add_comet_slot(&mut self, slot: CometCollateralSlot) -> bool {
        for i in 0..self.comet_slot_count {
            if self.comet_slots[i].comet == slot.comet
                && self.comet_slots[i].collateral_asset == slot.collateral_asset
            {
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
        (
            self.oracle.feed_count(),
            self.morpho_market_count,
            self.morpho_pos_count,
            self.aave_pos_count,
            self.comet_slot_count,
        )
    }

    /// Batched single-RTT on-chain refresh of Chainlink prices + Compound V3 collateral reserves
    /// + Morpho Blue market state. Never panics on transient RPC failures.
    pub fn refresh_from_rpc(&mut self, rpc: &ChainRpc, block: u64) {
        let tag = format!("0x{block:x}");
        let mut reqs: Vec<(&'static str, serde_json::Value)> = Vec::new();
        // Track what each batch entry corresponds to: (tag_kind, index)
        // 0 = oracle latestRoundData(), 1 = comet getCollateralReserves(asset), 2 = morpho oracle.price()
        let mut map: Vec<(u8, usize)> = Vec::new();

        // 0. Chainlink latestRoundData() selector: 0xfeaf968c
        for i in 0..self.oracle.feed_count() {
            let f = self.oracle.feeds()[i];
            if matches!(f.protocol, OracleProtocol::ChainlinkOcr2 | OracleProtocol::ChainlinkOcr1)
                && f.proxy != Address::ZERO
            {
                reqs.push(("eth_call", json!([{ "to": f.proxy, "data": "0xfeaf968c" }, tag])));
                map.push((0, i));
            }
        }

        // 1. Comet getCollateralReserves(address): selector 0x733214a3
        for i in 0..self.comet_slot_count {
            let s = &self.comet_slots[i];
            if !s.active || s.comet == Address::ZERO {
                continue;
            }
            let mut cd = [0u8; 36];
            cd[..4].copy_from_slice(&[0x73, 0x32, 0x14, 0xa3]);
            cd[16..36].copy_from_slice(s.collateral_asset.as_slice());
            reqs.push((
                "eth_call",
                json!([{ "to": s.comet, "data": format!("0x{}", alloy_primitives::hex::encode(cd)) }, tag]),
            ));
            map.push((1, i));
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
                _ => {}
            }
        }

        // Propagate fresh Chainlink USD prices to Comet slots.
        for i in 0..self.comet_slot_count {
            let s = &mut self.comet_slots[i];
            if s.base_asset == oracle::TOKEN_WETH && eth_usd_e8 > 0 {
                s.base_price_e8 = eth_usd_e8;
            }
            if s.collateral_asset == oracle::TOKEN_WETH && eth_usd_e8 > 0 {
                s.collateral_price_e8 = eth_usd_e8;
            } else if s.collateral_asset == oracle::TOKEN_WBTC && btc_usd_e8 > 0 {
                s.collateral_price_e8 = btc_usd_e8;
            } else if s.collateral_asset == oracle::TOKEN_WSTETH && wsteth_usd_e8 > 0 {
                s.collateral_price_e8 = wsteth_usd_e8;
            }
        }
    }

    /// Scans all watched Morpho Blue, Aave V3, and Compound V3 positions at current state
    /// (Top-Of-Block liquidations) and routes profitable candidates through `PoolGraph`.
    /// Returns the number of profitable candidates written into `out`, sorted by gross WETH profit.
    pub fn scan_tob<M: VenueMath>(
        &self,
        graph: &PoolGraph,
        math: &M,
        base_fee_wei: u128,
        out: &mut Vec<LiquidationCandidate>,
    ) -> usize {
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
                if u.new_answer > 0 && u.old_answer > 0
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
                LiquidationPayload::Morpho {
                    market: *market,
                    borrower: plan.borrower,
                    seized_assets: plan.seized_assets,
                    repaid_shares: plan.repaid_shares,
                },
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
            let Some(plan) = compound_v3::evaluate_slot(slot, c_ov, b_ov) else {
                continue;
            };
            // Allow 1% slippage buffer on minCollateralAmount for safety.
            let min_coll = plan.expected_collateral_out.saturating_mul(U256::from(99u64)) / U256::from(100u64);
            if let Some(cand) = self.route_and_price(
                graph,
                math,
                base_fee_wei,
                LiquidationProtocol::CompoundV3,
                plan.collateral_asset,
                plan.base_asset,
                plan.expected_collateral_out,
                plan.base_amount,
                460_000,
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
        let (swap_steps, swap_len, debt_out) =
            find_best_swap_route(graph, math, collateral_token, debt_token, seized_amount)?;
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

    // 2-hop via intermediate hubs (capped at top 8 outgoing edges per intermediate to keep O(1) fast)
    let mut first_hops: [(u16, U256); 8] = [(0, U256::ZERO); 8];
    let mut fh_count = 0usize;
    for &ei in graph.outgoing_edges(tid_in) {
        let e = &graph.edges[ei as usize];
        if !e.active || e.to_token == tid_out || e.to_token == tid_in {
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
        if fh_count < 8 {
            first_hops[fh_count] = (ei, mid_out);
            fh_count += 1;
        } else {
            let mut min_idx = 0;
            for k in 1..8 {
                if first_hops[k].1 < first_hops[min_idx].1 {
                    min_idx = k;
                }
            }
            if mid_out > first_hops[min_idx].1 {
                first_hops[min_idx] = (ei, mid_out);
            }
        }
    }

    for &(ei1, mid_out) in &first_hops[..fh_count] {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{PoolData, PoolEntry, PoolId, UniV2State, VenueKind};
    use crate::venues::ExactVenueMath;
    use alloy_primitives::address;

    fn mock_v2_graph(
        token_a: Address,
        token_b: Address,
        res_a: u128,
        res_b: u128,
    ) -> Box<PoolGraph> {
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
            data: PoolData::UniV2(UniV2State {
                reserve0: res_a,
                reserve1: res_b,
                fee_ppm: 3_000,
            }),
        };
        g.add_pool(entry);
        g
    }

    #[test]
    fn engine_scans_and_encodes_profitable_morpho_oracle_backrun() {
        let math = ExactVenueMath;
        // Deep wstETH / WETH UniV2 pool at 1 wstETH = 1.15 WETH
        let g = mock_v2_graph(
            oracle::TOKEN_WSTETH,
            addrs::WETH,
            10_000 * morpho::WAD,
            11_500 * morpho::WAD,
        );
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
}
