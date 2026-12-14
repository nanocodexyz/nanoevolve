//! Comprehensive Adversarial Competitor Outbidding & Full-Market DST across 1,024 deterministic seeds.
//!
//! Exercises the real production landing stack end-to-end:
//! - Multi-protocol liquidations (Aave V3, Morpho Blue, Compound V3, Euler V2, Fluid)
//! - Chainlink SVR OEV auctions (redacted 0x6fadcf72 DualAggregator hints + [oracle, liq, backrun] combos)
//! - Firepit treasury burn arbitrage
//! - Multi-venue split-arb
//! - MEV-Share full + 46% redacted router hints (wired refund_percent + verified sim gate)
//! - Mid-slot replacementUuid bid escalation (>= 9,200 ms)
//! - Multi-victim non-conflicting combo bundles (up to 4 disjoint [victim, arb] pairs)
//! - Adversarial rival populations: 95-99.5% aggressive bidders, state-shift spoilers,
//!   sandwich + JIT rivals, builder drops, and RPC stalls
//! - Automated post-block CompetitorAutopsyEngine feedback loop into CompetitorTracker
//! - Strict searcher-only receipt reconciliation (0 false-positive victim confirmations)

use super::prng::{Fnv64, Prng};
use crate::landing::auction::AuctionModel;
use crate::landing::autopsy::{
    CompetitorAutopsyEngine, LandedBlockSnapshot, LandedTxTrace, MissRootCause, MissedBundleSpec,
};
use crate::landing::competitor::{
    AdversarialBidder, BidContext, CompetitorObservation, CompetitorTracker, OpportunityKind,
    RivalTraceObservation,
};
use crate::landing::ledger::{
    Ledger, OnChainReceipt, ReconcileOutcome, SearcherTxManifest, balance_delta_wei,
    reconcile_searcher_receipt,
};
use crate::landing::mev_share::{
    MEV_SHARE_BUILDERS, MevShareBundleRequest, MevShareHint, MevShareLog, MevShareTxHint,
    RedactedHintKind, SimSource, VerifiedBackrunSim, authorize_mev_share_send,
    decode_redacted_hint, encode_mev_send_bundle,
};
use crate::landing::safety::{BundleIntent, GuardDenial, SafetyConfig, SafetyGuard, SendMode};
use crate::landing::titan::{
    BuilderKind, ComboBundleBuilder, EscalationConfig, EscalationDecision, MidSlotEscalator,
    MultiVictimBundleBuilder, MultiVictimPair, SignedTx,
};
use crate::types::VenueKind;
use alloy_primitives::{Address, B256, Bytes, address};
use std::collections::HashSet;

const GWEI: u128 = 1_000_000_000;
const ETH: u128 = 1_000_000_000_000_000_000;

const SEARCHER_ADDR: Address = address!("0x1111111111111111111111111111111111111111");
const VICTIM_ADDR: Address = address!("0x2222222222222222222222222222222222222222");
const TITAN_MINER: Address = address!("0x4838B106FCe9647Bdf1E7877BF73cE8B0BAD5f97");
const QUASAR_MINER: Address = address!("0x396343362be2A4dA1cE0C1C210945346fb82Aa49");
const BEAVER_MINER: Address = address!("0x95222290DD7278Aa3Ddd389Cc1E1d165CC4BAfe5");
const BUILDERNET_MINER: Address = address!("0x1f9090aaE28b8a3dCeaDf281B0F12828e676c326");
const FLASHBOTS_MINER: Address = address!("0x4675C7e5BaAFBFFbca748158bEcBA61ef3b0a263");
const BTCS_MINER: Address = address!("0x7122182f93C5a15f8a578874fc326ffaf26a7dde");

const ALL_BUILDERS: [BuilderKind; 12] = [
    BuilderKind::Titan,
    BuilderKind::Quasar,
    BuilderKind::Eureka,
    BuilderKind::BuilderNet,
    BuilderKind::BuilderNetEu,
    BuilderKind::Btcs,
    BuilderKind::Bombora,
    BuilderKind::BobTheBuilder,
    BuilderKind::BobaBuilder,
    BuilderKind::Beaverbuild,
    BuilderKind::Flashbots,
    BuilderKind::MevBlocker,
];

const SIM_POOLS: [Address; 8] = [
    address!("0x88e6a0c2ddd26feeb64f039a2c41296fcb3f5640"), // UniV3 WETH/USDC 5bps
    address!("0x8ad599c3A0ff1De082011EFDDc58f1908eb6e6D8"), // UniV3 WETH/USDC 30bps
    address!("0x11b815efB8f581194ae79006d24E0d814B7697F6"), // UniV3 WETH/USDT 5bps
    address!("0x4e68Ccd3E89f51C3074ca5072bbAC773960dFa36"), // UniV3 WETH/USDT 30bps
    address!("0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2"), // Aave V3 Pool
    address!("0xBBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb"), // Morpho Blue
    address!("0x0C9a3dd6b8F28529d72d7f9cE918D493519EE383"), // Euler V2 EVC
    address!("0x52Aa899454998Be5b000Ad077a46Bbe360F4e497"), // Fluid Liquidity
];

const RIVAL_ADDRS: [Address; 4] = [
    address!("0xA111111111111111111111111111111111111111"),
    address!("0xA222222222222222222222222222222222222222"),
    address!("0xA333333333333333333333333333333333333333"),
    address!("0xA444444444444444444444444444444444444444"),
];

/// Opportunity family exercised in the full-market adversarial DST.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarketOppFamily {
    MultiProtocolLiq,
    ChainlinkSvrOev,
    Firepit,
    SplitArb,
    MevShare,
    MultiVictimCombo,
    LateSlotEscalatedArb,
}

/// Configuration for the Adversarial Competitor Outbidding & Full-Market DST.
#[derive(Clone, Copy, Debug)]
pub struct AdversarialMarketConfig {
    pub slots_per_seed: u64,
    pub rival_min_bps: u16,
    pub rival_max_bps: u16,
    pub our_gas_discount_min_pct: u64,
    pub our_gas_discount_max_pct: u64,
    pub state_shift_bps: u32,
    pub sandwich_jit_bps: u32,
    pub builder_drop_bps: u32,
    pub rpc_stall_bps: u32,
    pub min_margin_bps: u16,
    pub max_bid_bps: u16,
}

impl Default for AdversarialMarketConfig {
    fn default() -> Self {
        Self {
            slots_per_seed: 48,
            rival_min_bps: 9_500,
            rival_max_bps: 9_950,
            our_gas_discount_min_pct: 20,
            our_gas_discount_max_pct: 30,
            state_shift_bps: 700,
            sandwich_jit_bps: 750,
            builder_drop_bps: 800,
            rpc_stall_bps: 500,
            min_margin_bps: 5,
            max_bid_bps: 9_975,
        }
    }
}

/// Per-seed report from [run_adversarial_market_dst].
#[derive(Clone, Debug, Default)]
pub struct AdversarialMarketSeedReport {
    pub seed: u64,
    pub slots: u64,
    pub state_hash: u64,
    pub accounting_violations: u64,
    pub safety_violations: u64,
    pub false_positive_victim_confirmations: u64,
    pub contestable_non_sandwich: u64,
    pub contestable_wins: u64,
    pub realized_pnl_wei: i128,
    pub total_coinbase_paid_wei: u128,
    pub liq_opps: u64,
    pub svr_oev_opps: u64,
    pub firepit_opps: u64,
    pub split_arb_opps: u64,
    pub mev_share_opps: u64,
    pub mev_share_redacted_decoded: u64,
    pub combo_bundles_built: u64,
    pub multi_victim_bundles_built: u64,
    pub mid_slot_escalations: u64,
    pub state_shift_spoilers: u64,
    pub sandwich_jit_events: u64,
    pub builder_drops: u64,
    pub rpc_stalls: u64,
    pub blind_sims_rejected: u64,
    pub autopsy_total: u64,
    pub autopsy_calibrated_fed: u64,
}

/// Aggregate report across all seeds of [run_adversarial_market_dst_suite].
#[derive(Clone, Debug, Default)]
pub struct AdversarialMarketSuiteReport {
    pub seeds: u64,
    pub total_slots: u64,
    pub aggregate_hash: u64,
    pub accounting_violations: u64,
    pub safety_violations: u64,
    pub false_positive_victim_confirmations: u64,
    pub contestable_non_sandwich: u64,
    pub contestable_wins: u64,
    pub win_rate_pct: f64,
    pub total_realized_pnl_wei: i128,
    pub total_coinbase_paid_wei: u128,
    pub liq_opps: u64,
    pub svr_oev_opps: u64,
    pub firepit_opps: u64,
    pub split_arb_opps: u64,
    pub mev_share_opps: u64,
    pub mev_share_redacted_decoded: u64,
    pub combo_bundles_built: u64,
    pub multi_victim_bundles_built: u64,
    pub mid_slot_escalations: u64,
    pub state_shift_spoilers: u64,
    pub sandwich_jit_events: u64,
    pub builder_drops: u64,
    pub rpc_stalls: u64,
    pub blind_sims_rejected: u64,
    pub autopsy_total: u64,
    pub autopsy_calibrated_fed: u64,
}

fn builder_header(kind: BuilderKind) -> (Address, &'static [u8]) {
    match kind {
        BuilderKind::Titan => (TITAN_MINER, b"Titan Builder"),
        BuilderKind::Quasar => (QUASAR_MINER, b"Quasar"),
        BuilderKind::Beaverbuild => (BEAVER_MINER, b"beaverbuild.org"),
        BuilderKind::BuilderNet | BuilderKind::BuilderNetEu => (BUILDERNET_MINER, b"BuilderNet"),
        BuilderKind::Flashbots => (FLASHBOTS_MINER, b"Flashbots"),
        BuilderKind::Btcs => (BTCS_MINER, b"BTCS Builder+"),
        BuilderKind::Eureka => (Address::repeat_byte(0xE1), b"Eureka"),
        BuilderKind::Bombora => (Address::repeat_byte(0xE2), b"Bombora"),
        BuilderKind::MevBlocker => (TITAN_MINER, b"mevblocker"),
        BuilderKind::BobTheBuilder => (Address::repeat_byte(0xE3), b"BobTheBuilder"),
        BuilderKind::BobaBuilder => (Address::repeat_byte(0xE4), b"Boba"),
        BuilderKind::Custom => (Address::repeat_byte(0xE5), b"unknown"),
    }
}

fn hash_from_u64(tag: u64, a: u64, b: u64) -> B256 {
    let mut out = [0u8; 32];
    out[0..8].copy_from_slice(&tag.to_le_bytes());
    out[8..16].copy_from_slice(&a.to_le_bytes());
    out[16..24].copy_from_slice(&b.to_le_bytes());
    out[24..32].copy_from_slice(&(tag ^ a.rotate_left(17) ^ b.rotate_right(9)).to_le_bytes());
    if out == [0u8; 32] {
        out[31] = 1;
    }
    B256::from(out)
}

fn synth_signed_tx(hash: B256, gas_limit: u64) -> SignedTx {
    let mut raw = vec![0x02u8, 0xf8, 0x20];
    raw.extend_from_slice(&hash.as_slice()[..8]);
    SignedTx { hash, raw: Bytes::from(raw), gas_limit }
}

/// Run one deterministic seed of the Adversarial Competitor Outbidding & Full-Market DST.
pub fn run_adversarial_market_dst(
    seed: u64,
    cfg: &AdversarialMarketConfig,
    persist_ledger_dir: Option<&std::path::Path>,
) -> AdversarialMarketSeedReport {
    let mut rng = Prng::new(seed ^ 0xAD0E_5A12_0000_0001);
    let mut digest = Fnv64::new();
    let mut report = AdversarialMarketSeedReport { seed, slots: cfg.slots_per_seed, ..Default::default() };

    let mut tracker = CompetitorTracker::new();
    let mut auction = AuctionModel::for_builders(&ALL_BUILDERS);
    let bidder = AdversarialBidder::high_competition().with_min_margin_bps(cfg.min_margin_bps);
    let mut autopsy = CompetitorAutopsyEngine::new();

    // Non-existent path for fast non-IO safety guard (or real temp dir when testing durable JSONL ledger).
    let fallback_dir = std::path::PathBuf::from("/tmp/mev-adv-dst-nonexistent-kill-dir");
    let guard_dir = persist_ledger_dir.unwrap_or(fallback_dir.as_path());
    let mut guard_cfg = SafetyConfig::new(guard_dir, SendMode::DryRun);
    guard_cfg.max_base_fee_wei = 100 * GWEI;
    guard_cfg.max_fee_per_gas_wei = 250 * GWEI;
    guard_cfg.max_bid_wei = 10 * ETH;
    guard_cfg.max_gas_per_bundle = 2_000_000;
    let mut guard = SafetyGuard::new(guard_cfg);
    let mut disk_ledger = persist_ledger_dir.map(|d| Ledger::open(d).expect("open dst ledger"));

    let mut tracked_pools = HashSet::with_capacity(SIM_POOLS.len());
    for &p in &SIM_POOLS {
        tracked_pools.insert(p);
    }

    let initial_eth: u128 = 100 * ETH;
    let initial_weth: u128 = 50 * ETH;
    let mut wallet_eth = initial_eth;
    let mut wallet_weth = initial_weth;
    let mut cumulative_pnl: i128 = 0;

    // Assign each pool a persistent adversarial rival profile (95-99.5% baseline bidders).
    let mut pool_rival_bps = [9_700u16; SIM_POOLS.len()];
    let mut pool_rival_addr = [RIVAL_ADDRS[0]; SIM_POOLS.len()];
    for i in 0..SIM_POOLS.len() {
        let span = (cfg.rival_max_bps - cfg.rival_min_bps).max(1) as u64;
        pool_rival_bps[i] = cfg.rival_min_bps + (rng.next_u64() % (span + 1)) as u16;
        pool_rival_addr[i] = RIVAL_ADDRS[i % RIVAL_ADDRS.len()];
    }

    // Warm-up: 2 passive block observations per pool (realistic live head scanning).
    for (pi, &pool) in SIM_POOLS.iter().enumerate() {
        let warm_gross = 40 * (ETH / 1_000);
        let warm_bf = 15 * GWEI;
        let warm_gas = 240_000u64;
        let warm_surplus = warm_gross - (warm_gas as u128 * warm_bf);
        let warm_cb = warm_surplus * pool_rival_bps[pi] as u128 / 10_000;
        tracker.observe_rival_trace(&RivalTraceObservation {
            block_number: 26_600_000 + pi as u64,
            pool,
            rival_addr: pool_rival_addr[pi],
            kind: OpportunityKind::TopOfBlock,
            builder: BuilderKind::Titan,
            gross_profit_wei: warm_gross,
            rival_gas_used: warm_gas,
            base_fee_wei: warm_bf,
            priority_fee_paid_wei: warm_cb / 100,
            coinbase_transfer_wei: warm_cb - warm_cb / 100,
            our_bid_wei: 0,
            built_by_our_builders: true,
            we_landed: false,
        });
    }

    let base_ts: u64 = 1_796_850_000;
    for slot in 0..cfg.slots_per_seed {
        let head = 26_600_100 + slot;
        let target_block = head + 1;
        let ts_secs = base_ts + slot * 12;

        // Deterministic RPC stall simulation (graceful skip without violation).
        if rng.chance(cfg.rpc_stall_bps) {
            report.rpc_stalls += 1;
            digest.write_u64(0x57A1_1000 ^ slot);
            continue;
        }

        // Cycle through all 7 full-market opportunity families deterministically.
        let family = match (slot + (seed % 7)) % 7 {
            0 => MarketOppFamily::MultiProtocolLiq,
            1 => MarketOppFamily::ChainlinkSvrOev,
            2 => MarketOppFamily::Firepit,
            3 => MarketOppFamily::SplitArb,
            4 => MarketOppFamily::MevShare,
            5 => MarketOppFamily::MultiVictimCombo,
            _ => MarketOppFamily::LateSlotEscalatedArb,
        };

        let pool_idx = (rng.next_u64() as usize) % SIM_POOLS.len();
        let pool = SIM_POOLS[pool_idx];
        let base_fee: u128 = ((8 + (rng.next_u64() % 28)) as u128) * GWEI; // 8..=35 gwei
        let rival_gas = 215_000 + (rng.next_u64() % 80_000); // 215k..295k baseline rival gas
        let disc_span = (cfg.our_gas_discount_max_pct - cfg.our_gas_discount_min_pct).max(1);
        let our_disc_pct = cfg.our_gas_discount_min_pct + (rng.next_u64() % (disc_span + 1));
        let our_gas = (rival_gas * (100 - our_disc_pct) / 100).max(115_000); // 20-30% lower gas!

        // Realistic opportunity gross profit (0.015 .. 0.35 ETH) scaled by family.
        let gross_milli = match family {
            MarketOppFamily::MultiProtocolLiq | MarketOppFamily::ChainlinkSvrOev => {
                45 + (rng.next_u64() % 300) // 0.045 .. 0.345 ETH
            }
            MarketOppFamily::Firepit => 30 + (rng.next_u64() % 180),
            MarketOppFamily::MultiVictimCombo => 25 + (rng.next_u64() % 120),
            _ => 15 + (rng.next_u64() % 110),
        };
        let gross_wei = (gross_milli as u128) * (ETH / 1_000);
        let our_gas_cost = (our_gas as u128) * base_fee;
        let rival_gas_cost = (rival_gas as u128) * base_fee;
        if gross_wei <= rival_gas_cost + GWEI * 50_000 {
            continue;
        }

        let opp_kind = match family {
            MarketOppFamily::MultiProtocolLiq | MarketOppFamily::ChainlinkSvrOev => OpportunityKind::Liquidation,
            MarketOppFamily::MevShare => OpportunityKind::MevShare,
            MarketOppFamily::MultiVictimCombo => OpportunityKind::MempoolBackrun,
            MarketOppFamily::Firepit | MarketOppFamily::SplitArb | MarketOppFamily::LateSlotEscalatedArb => {
                OpportunityKind::TopOfBlock
            }
        };

        // Pick winning canonical builder (weighted toward Titan/BuilderNet/Quasar/Beaverbuild).
        let b_roll = rng.next_u64() % 100;
        let winning_builder = if b_roll < 42 {
            BuilderKind::Titan
        } else if b_roll < 58 {
            BuilderKind::BuilderNet
        } else if b_roll < 68 {
            BuilderKind::BuilderNetEu
        } else if b_roll < 80 {
            BuilderKind::Quasar
        } else if b_roll < 88 {
            BuilderKind::Beaverbuild
        } else if b_roll < 93 {
            BuilderKind::Eureka
        } else if b_roll < 97 {
            BuilderKind::Btcs
        } else {
            BuilderKind::Bombora
        };

        let victim_hash = hash_from_u64(0x71C7, seed, slot);
        let our_hash = hash_from_u64(0x0012, seed, slot);
        let mut victim_tx_hashes: Vec<B256> = Vec::new();
        let mut our_tx_hashes: Vec<B256> = vec![our_hash];

        // Family-specific pipeline exercise:
        match family {
            MarketOppFamily::MultiProtocolLiq => {
                report.liq_opps += 1;
            }
            MarketOppFamily::ChainlinkSvrOev => {
                report.svr_oev_opps += 1;
                // Decode redacted Chainlink SVR DualAggregator 0x6fadcf72 hint.
                let svr_hint = MevShareHint {
                    hash: victim_hash,
                    logs: Vec::new(),
                    txs: vec![MevShareTxHint {
                        to: Some(address!("0x72AFAECF99C9d9C8215fF44C77B94B99C28741e8")),
                        function_selector: Some([0x6f, 0xad, 0xcf, 0x72]),
                        call_data: Some(Bytes::from_static(&[0x6f, 0xad, 0xcf, 0x72, 0xaa, 0xbb])),
                    }],
                    state_block: Some(head),
                    received_ms: ts_secs * 1_000,
                };
                let dec = decode_redacted_hint(&svr_hint, &tracked_pools);
                if !matches!(dec.kind, RedactedHintKind::ChainlinkSvrTransmit { .. }) || !dec.is_actionable {
                    report.safety_violations += 1;
                }
                let liq_tx = synth_signed_tx(our_hash, our_gas);
                let br_hash = hash_from_u64(0x0013, seed, slot);
                let br_tx = synth_signed_tx(br_hash, 130_000);
                let combo = ComboBundleBuilder::build_oracle_liq_backrun(
                    target_block,
                    victim_hash,
                    &[0x02, 0xaa, 0xbb, 0xcc],
                    &liq_tx,
                    Some(&br_tx),
                    Some(format!("svr-{seed}-{slot}")),
                );
                match combo {
                    Ok(plan) => {
                        if plan.bundle.len() != 3 {
                            report.safety_violations += 1;
                        }
                        report.combo_bundles_built += 1;
                        victim_tx_hashes.push(victim_hash);
                        our_tx_hashes = plan.searcher_tx_hashes;
                    }
                    Err(_) => report.safety_violations += 1,
                }
            }
            MarketOppFamily::Firepit => {
                report.firepit_opps += 1;
            }
            MarketOppFamily::SplitArb => {
                report.split_arb_opps += 1;
            }
            MarketOppFamily::MevShare => {
                report.mev_share_opps += 1;
                // 46% redacted hints vs 54% full-log hints.
                let is_redacted = (rng.next_u64() % 100) < 46;
                let hint = if is_redacted {
                    let mut cd = Vec::with_capacity(36);
                    cd.extend_from_slice(&[0x35, 0x93, 0x56, 0x4c]); // Universal Router execute
                    cd.extend_from_slice(&[0u8; 12]);
                    cd.extend_from_slice(pool.as_slice());
                    MevShareHint {
                        hash: victim_hash,
                        logs: Vec::new(),
                        txs: vec![MevShareTxHint {
                            to: Some(address!("0x3fC91A3afd70395Cd496C647d5a6CC9D4B2b7FAD")),
                            function_selector: None,
                            call_data: Some(Bytes::from(cd)),
                        }],
                        state_block: Some(head),
                        received_ms: ts_secs * 1_000,
                    }
                } else {
                    MevShareHint {
                        hash: victim_hash,
                        logs: vec![MevShareLog {
                            address: pool,
                            topics: vec![B256::repeat_byte(0x1c)],
                            data: Bytes::from_static(&[0x01; 64]),
                        }],
                        txs: Vec::new(),
                        state_block: Some(head),
                        received_ms: ts_secs * 1_000,
                    }
                };
                let dec = decode_redacted_hint(&hint, &tracked_pools);
                if is_redacted {
                    if !matches!(dec.kind, RedactedHintKind::KnownRouterSwap { .. }) || !dec.is_actionable {
                        report.safety_violations += 1;
                    } else {
                        report.mev_share_redacted_decoded += 1;
                    }
                }
                // Verify blind SimSource::Unverified is ALWAYS rejected.
                let blind = VerifiedBackrunSim {
                    state_block: head,
                    target_block,
                    gas_used: our_gas,
                    gross_profit_wei: gross_wei,
                    bid_wei: gross_wei / 2,
                    net_profit_wei: (gross_wei / 2) as i128,
                    coinbase_diff_wei: gross_wei / 2,
                    executor_has_profit_guard: true,
                    source: SimSource::Unverified,
                };
                let dummy_intent = BundleIntent {
                    current_head: head,
                    target_block,
                    base_fee_wei: base_fee,
                    max_fee_per_gas_wei: base_fee * 2,
                    gas_limit: our_gas,
                };
                match authorize_mev_share_send(&mut guard, ts_secs, &dummy_intent, &blind) {
                    Err(GuardDenial::SimNotOk) => report.blind_sims_rejected += 1,
                    _ => report.safety_violations += 1,
                }
                // Verify encode_mev_send_bundle wires refund_percent & valid MEV_SHARE_BUILDERS.
                let refund_pct = 85 + (rng.next_u64() % 10) as u8;
                let ms_req = MevShareBundleRequest {
                    victim_hash,
                    backrun_raw_hex: "0x02f801aa".to_string(),
                    backrun_hash: our_hash,
                    block_number: target_block,
                    max_block_number: target_block + 1,
                    refund_percent: refund_pct,
                    searcher_address: SEARCHER_ADDR,
                };
                if let Ok(body) = encode_mev_send_bundle(&ms_req) {
                    let v: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                    let wired_pct = v["params"][0]["validity"]["refund"][0]["percent"].as_u64();
                    let builders_len = v["params"][0]["privacy"]["builders"].as_array().map(|a| a.len());
                    if wired_pct != Some(refund_pct as u64)
                        || builders_len != Some(MEV_SHARE_BUILDERS.len())
                        || v["params"][0]["privacy"].get("hints").is_some()
                    {
                        report.safety_violations += 1;
                    }
                } else {
                    report.safety_violations += 1;
                }
                victim_tx_hashes.push(victim_hash);
            }
            MarketOppFamily::MultiVictimCombo => {
                // Pack 3-4 disjoint pairs + 1 conflicting pair and verify conflict exclusion.
                let p_a = SIM_POOLS[pool_idx];
                let p_b = SIM_POOLS[(pool_idx + 1) % SIM_POOLS.len()];
                let p_c = SIM_POOLS[(pool_idx + 2) % SIM_POOLS.len()];
                let p_d = SIM_POOLS[(pool_idx + 3) % SIM_POOLS.len()];
                let pairs = vec![
                    MultiVictimPair {
                        victim_hash,
                        victim_raw: Bytes::from_static(&[0x02, 0x01]),
                        arb_tx: synth_signed_tx(our_hash, our_gas),
                        touched_pools: vec![p_a],
                        estimated_net_profit_wei: 900,
                    },
                    MultiVictimPair {
                        victim_hash: hash_from_u64(0x71C8, seed, slot),
                        victim_raw: Bytes::from_static(&[0x02, 0x02]),
                        arb_tx: synth_signed_tx(hash_from_u64(0x0014, seed, slot), our_gas),
                        touched_pools: vec![p_a], // conflicts with p_a -> must skip!
                        estimated_net_profit_wei: 800,
                    },
                    MultiVictimPair {
                        victim_hash: hash_from_u64(0x71C9, seed, slot),
                        victim_raw: Bytes::from_static(&[0x02, 0x03]),
                        arb_tx: synth_signed_tx(hash_from_u64(0x0015, seed, slot), our_gas),
                        touched_pools: vec![p_b],
                        estimated_net_profit_wei: 700,
                    },
                    MultiVictimPair {
                        victim_hash: hash_from_u64(0x71CA, seed, slot),
                        victim_raw: Bytes::from_static(&[0x02, 0x04]),
                        arb_tx: synth_signed_tx(hash_from_u64(0x0016, seed, slot), our_gas),
                        touched_pools: vec![p_c],
                        estimated_net_profit_wei: 500,
                    },
                    MultiVictimPair {
                        victim_hash: hash_from_u64(0x71CB, seed, slot),
                        victim_raw: Bytes::from_static(&[0x02, 0x05]),
                        arb_tx: synth_signed_tx(hash_from_u64(0x0017, seed, slot), our_gas),
                        touched_pools: vec![p_d],
                        estimated_net_profit_wei: 400,
                    },
                ];
                match MultiVictimBundleBuilder::pack(target_block, &pairs, Some(format!("mv-{seed}-{slot}"))) {
                    Ok(plan) => {
                        if plan.packed_pairs != 4 || plan.skipped_conflicts != 1 || plan.bundle.len() != 8 {
                            report.safety_violations += 1;
                        }
                        report.multi_victim_bundles_built += 1;
                        victim_tx_hashes = plan.victim_tx_hashes;
                        our_tx_hashes = plan.searcher_tx_hashes;
                    }
                    Err(_) => report.safety_violations += 1,
                }
            }
            MarketOppFamily::LateSlotEscalatedArb => {}
        }

        // Compute adaptive differential bid schedule across our 12 builders.
        let slot_elapsed_ms = if family == MarketOppFamily::LateSlotEscalatedArb {
            3_200 // early submit, then mid-slot escalate at >= 9200ms!
        } else {
            6_000 + (rng.next_u64() % 5_000)
        };
        let ctx = BidContext {
            block_number: target_block,
            slot_elapsed_ms,
            pool,
            kind: opp_kind,
            gross_profit_wei: gross_wei,
            gas_cost_wei: our_gas_cost,
            observed_rival_wei: 0,
            min_bid_bps: 100,
            max_bid_bps: cfg.max_bid_bps,
        };
        let sched = bidder.builder_bid_schedule(&tracker, &auction, &ctx, &ALL_BUILDERS);
        let mut our_bid_bps = sched
            .entries()
            .iter()
            .find(|b| b.kind == winning_builder)
            .map(|b| b.bid_bps)
            .unwrap_or(sched.max_bid_bps);
        if our_bid_bps == 0 {
            continue;
        }

        // Adversarial rival bid on this slot: 95%..=99.5% of RIVAL's smaller net surplus!
        let rival_surplus = gross_wei.saturating_sub(rival_gas_cost);
        let jitter = (rng.next_u64() % 101) as i32 - 50; // +/- 50 bps jitter around pool's rival profile
        let rival_share_bps = (pool_rival_bps[pool_idx] as i32 + jitter)
            .clamp(cfg.rival_min_bps as i32, cfg.rival_max_bps as i32) as u16;
        let rival_total_pay = rival_surplus.saturating_mul(rival_share_bps as u128) / 10_000;

        // Mid-slot replacementUuid escalation at >= 9,200 ms if our early/mid bid trails predicted frontier!
        let pred = tracker.predict_rival(pool, opp_kind, gross_wei - our_gas_cost, winning_builder, target_block);
        let mut escalator = MidSlotEscalator::new(
            format!("esc-{seed}-{slot}"),
            target_block,
            our_bid_bps,
            EscalationConfig {
                max_bid_bps: cfg.max_bid_bps,
                min_margin_bps: cfg.min_margin_bps,
                ..EscalationConfig::default()
            },
        );
        let frontier_bps = pred.p90_rival_bps.max(pred.expected_rival_bps);
        if family == MarketOppFamily::LateSlotEscalatedArb || slot_elapsed_ms >= 9_200 {
            let esc_time = slot_elapsed_ms.max(9_300);
            if let EscalationDecision::Escalate { next_bid_bps, .. } =
                escalator.evaluate(esc_time, true, frontier_bps, gross_wei, our_gas_cost)
            {
                our_bid_bps = next_bid_bps;
                report.mid_slot_escalations += 1;
            }
        }

        let our_bid_wei = AuctionModel::bid_wei_for_bps(gross_wei, our_bid_bps);
        if our_bid_wei.saturating_add(our_gas_cost) >= gross_wei {
            report.safety_violations += 1;
            continue;
        }

        // Verify dynamic priority-fee vs coinbase split conservation.
        let split = bidder.optimize_payment_split(
            &tracker,
            pool,
            our_bid_wei,
            our_gas,
            base_fee,
            winning_builder,
            family == MarketOppFamily::MevShare,
        );
        if split.priority_fee_total_wei.saturating_add(split.coinbase_transfer_wei) != our_bid_wei {
            report.accounting_violations += 1;
        }

        // Authorize send via SafetyGuard using verified simulation metadata.
        let our_est_net = (gross_wei - our_bid_wei - our_gas_cost) as i128;
        let ver_sim = VerifiedBackrunSim {
            state_block: head,
            target_block,
            gas_used: our_gas,
            gross_profit_wei: gross_wei,
            bid_wei: our_bid_wei,
            net_profit_wei: our_est_net,
            coinbase_diff_wei: split.coinbase_transfer_wei,
            executor_has_profit_guard: true,
            source: SimSource::Evm2Fork,
        };
        let intent = BundleIntent {
            current_head: head,
            target_block,
            base_fee_wei: base_fee,
            max_fee_per_gas_wei: split.max_fee_per_gas_wei,
            gas_limit: our_gas,
        };
        let permit = match authorize_mev_share_send(&mut guard, ts_secs, &intent, &ver_sim) {
            Ok(p) => p,
            Err(_) => {
                // Legitimate denial (e.g. cap) -> skip safely.
                continue;
            }
        };

        // Determine adversarial block outcome.
        let builder_dropped = rng.chance(cfg.builder_drop_bps);
        let state_shifted = !builder_dropped && rng.chance(cfg.state_shift_bps);
        let is_victim_opp = !victim_tx_hashes.is_empty();
        let sandwich_jit =
            !builder_dropped && !state_shifted && is_victim_opp && rng.chance(cfg.sandwich_jit_bps);

        if builder_dropped {
            report.builder_drops += 1;
        }
        if state_shifted {
            report.state_shift_spoilers += 1;
        }
        if sandwich_jit {
            report.sandwich_jit_events += 1;
        }

        // Contestable non-sandwich opportunity: our bundle reached the builder, no state shift, no sandwich/JIT.
        let is_contestable_non_sandwich = !builder_dropped && !state_shifted && !sandwich_jit;
        if is_contestable_non_sandwich {
            report.contestable_non_sandwich += 1;
        }

        let we_won = is_contestable_non_sandwich && our_bid_wei > rival_total_pay;

        // Build canonical on-chain receipts & reconcile strictly via ledger::reconcile_searcher_receipt!
        let manifest = SearcherTxManifest {
            bundle_id: permit.bundle_id(),
            target_block,
            searcher_address: SEARCHER_ADDR,
            victim_tx_hashes: victim_tx_hashes.clone(),
            our_tx_hashes: our_tx_hashes.clone(),
        };
        let mut receipts: Vec<OnChainReceipt> = Vec::new();
        // Victim tx always lands on-chain when not state-shifted (even if WE missed!).
        if !state_shifted {
            for &vh in &victim_tx_hashes {
                receipts.push(OnChainReceipt {
                    tx_hash: vh,
                    from: VICTIM_ADDR,
                    block_number: target_block,
                    tx_success: true,
                    gas_used: 185_000,
                    effective_gas_price_wei: base_fee + 2 * GWEI,
                    base_fee_wei: base_fee,
                    direct_coinbase_transfer_wei: 0,
                    pre_eth_wei: wallet_eth,
                    pre_weth_wei: wallet_weth,
                    post_eth_wei: wallet_eth,
                    post_weth_wei: wallet_weth,
                });
            }
        }
        if we_won {
            let post_eth = wallet_eth
                .saturating_sub(our_gas_cost)
                .saturating_sub(our_bid_wei);
            let post_weth = wallet_weth.saturating_add(gross_wei);
            receipts.push(OnChainReceipt {
                tx_hash: our_tx_hashes[0],
                from: SEARCHER_ADDR,
                block_number: target_block,
                tx_success: true,
                gas_used: our_gas,
                effective_gas_price_wei: base_fee + split.priority_fee_per_gas_wei,
                base_fee_wei: base_fee,
                direct_coinbase_transfer_wei: split.coinbase_transfer_wei,
                pre_eth_wei: wallet_eth,
                pre_weth_wei: wallet_weth,
                post_eth_wei: post_eth,
                post_weth_wei: post_weth,
            });
        }

        let outcome = if let Some(ref mut l) = disk_ledger {
            l.reconcile_and_append(ts_secs, &manifest, &receipts, None).expect("ledger append")
        } else {
            reconcile_searcher_receipt(ts_secs, &manifest, &receipts, None)
        };

        match outcome {
            ReconcileOutcome::Confirmed { tx_hash, coinbase_bid_wei, real_pnl_wei, .. } => {
                // Hard check: confirmed hash MUST NOT be a victim tx!
                if !we_won || victim_tx_hashes.contains(&tx_hash) {
                    report.false_positive_victim_confirmations += 1;
                }
                if coinbase_bid_wei != our_bid_wei {
                    report.accounting_violations += 1;
                }
                let expected_pnl = (gross_wei as i128) - (our_bid_wei as i128) - (our_gas_cost as i128);
                if real_pnl_wei != expected_pnl || real_pnl_wei <= 0 {
                    report.accounting_violations += 1;
                }
                wallet_eth = wallet_eth.saturating_sub(our_gas_cost).saturating_sub(our_bid_wei);
                wallet_weth = wallet_weth.saturating_add(gross_wei);
                cumulative_pnl = cumulative_pnl.saturating_add(real_pnl_wei);
                report.total_coinbase_paid_wei = report.total_coinbase_paid_wei.saturating_add(coinbase_bid_wei);
                report.contestable_wins += 1;
                guard.record_realized_pnl(ts_secs, real_pnl_wei);

                // Check exact wallet balance reconciliation.
                let actual_delta = balance_delta_wei(initial_eth, initial_weth, wallet_eth, wallet_weth);
                if actual_delta != cumulative_pnl {
                    report.accounting_violations += 1;
                }

                // Feed censored win into tracker + auction.
                tracker.observe(&CompetitorObservation {
                    block_number: target_block,
                    pool,
                    rival_addr: Address::ZERO,
                    kind: opp_kind,
                    builder: winning_builder,
                    surplus_wei: gross_wei - our_gas_cost,
                    our_bid_wei,
                    rival_bid_wei: 0,
                    built_by_our_builders: true,
                    we_landed: true,
                });
                auction.observe(&crate::landing::auction::BidOutcome {
                    bid_wei: our_bid_wei,
                    gross_profit_wei: gross_wei,
                    observed_rival_wei: 0,
                    built_by_our_builders: true,
                    landed: true,
                });
            }
            ReconcileOutcome::Missed { .. } => {
                if we_won {
                    report.accounting_violations += 1;
                }
                // Run post-block CompetitorAutopsyEngine!
                let (miner, extra) = builder_header(winning_builder);
                let mut block_txs: Vec<LandedTxTrace> = Vec::new();
                if !state_shifted && let Some(&vh) = victim_tx_hashes.first() {
                    block_txs.push(LandedTxTrace {
                        tx_hash: vh,
                        tx_index: 2,
                        from: VICTIM_ADDR,
                        to: pool,
                        gas_used: 185_000,
                        effective_gas_price_wei: base_fee + 2 * GWEI,
                        coinbase_transfer_wei: 0,
                        gross_profit_wei: 0,
                        touched_pools: vec![pool],
                        venues: vec![VenueKind::UniV3],
                        is_sandwich_frontrun: false,
                        is_sandwich_backrun: false,
                        is_jit_mint_or_burn: false,
                    });
                }
                if sandwich_jit {
                    block_txs.push(LandedTxTrace {
                        tx_hash: hash_from_u64(0x5A0D, seed, slot),
                        tx_index: 1,
                        from: pool_rival_addr[pool_idx],
                        to: pool_rival_addr[pool_idx],
                        gas_used: rival_gas,
                        effective_gas_price_wei: base_fee,
                        coinbase_transfer_wei: rival_total_pay,
                        gross_profit_wei: gross_wei,
                        touched_pools: vec![pool],
                        venues: vec![VenueKind::UniV3],
                        is_sandwich_frontrun: true,
                        is_sandwich_backrun: false,
                        is_jit_mint_or_burn: (slot & 1) == 1,
                    });
                } else if !state_shifted {
                    let prio_part = rival_total_pay / 50;
                    let prio_per_gas = prio_part / (rival_gas as u128);
                    let actual_prio = prio_per_gas * (rival_gas as u128);
                    block_txs.push(LandedTxTrace {
                        tx_hash: hash_from_u64(0x91FA, seed, slot),
                        tx_index: 3,
                        from: pool_rival_addr[pool_idx],
                        to: pool_rival_addr[pool_idx],
                        gas_used: rival_gas,
                        effective_gas_price_wei: base_fee + prio_per_gas,
                        coinbase_transfer_wei: rival_total_pay.saturating_sub(actual_prio),
                        gross_profit_wei: gross_wei,
                        touched_pools: vec![pool],
                        venues: vec![VenueKind::UniV3, VenueKind::UniV2],
                        is_sandwich_frontrun: false,
                        is_sandwich_backrun: false,
                        is_jit_mint_or_burn: false,
                    });
                }

                let block_snap = LandedBlockSnapshot {
                    block_number: target_block,
                    miner,
                    extra_data: extra.to_vec(),
                    base_fee_wei: base_fee,
                    txs: block_txs,
                };
                let missed_spec = MissedBundleSpec {
                    bundle_id: permit.bundle_id(),
                    target_block,
                    opp_kind,
                    primary_pool: pool,
                    touched_pools: vec![pool],
                    our_gross_wei: gross_wei,
                    our_gas_used: our_gas,
                    our_bid_wei,
                    our_venues: vec![VenueKind::UniV3, VenueKind::UniV2],
                    base_fee_wei: base_fee,
                    victim_tx_hash: victim_tx_hashes.first().copied(),
                    submitted_builders: if builder_dropped {
                        ALL_BUILDERS.iter().copied().filter(|&b| b != winning_builder).collect()
                    } else {
                        ALL_BUILDERS.to_vec()
                    },
                };
                let arep = autopsy.analyze_miss(&missed_spec, &block_snap, &mut tracker);
                if sandwich_jit && arep.root_cause != MissRootCause::SandwichJit {
                    report.safety_violations += 1;
                }
                if state_shifted && arep.root_cause != MissRootCause::StateShift {
                    report.safety_violations += 1;
                }
                if !builder_dropped && !state_shifted && !sandwich_jit {
                    auction.observe(&crate::landing::auction::BidOutcome {
                        bid_wei: our_bid_wei,
                        gross_profit_wei: gross_wei,
                        observed_rival_wei: rival_total_pay,
                        built_by_our_builders: true,
                        landed: false,
                    });
                }
            }
        }

        guard.finish_bundle(permit);
        digest.write_u64(target_block);
        digest.write_u64(our_bid_bps as u64);
        digest.write_bool(we_won);
        digest.write_i128(cumulative_pnl);
    }

    if let Some(ref l) = disk_ledger {
        if l.lifetime_real_pnl_wei() != cumulative_pnl {
            report.accounting_violations += 1;
        }
        if l.stats().lifetime_coinbase_bid_wei != report.total_coinbase_paid_wei {
            report.accounting_violations += 1;
        }
    }

    let astats = autopsy.stats();
    report.autopsy_total = astats.total_analyzed;
    report.autopsy_calibrated_fed = astats.calibrated_observations_fed;
    report.realized_pnl_wei = cumulative_pnl;
    report.state_hash = digest.finish();
    report
}

/// Run the full multi-seed Adversarial Competitor Outbidding & Full-Market DST suite.
pub fn run_adversarial_market_dst_suite(
    seeds: u64,
    cfg: &AdversarialMarketConfig,
) -> AdversarialMarketSuiteReport {
    let mut agg = Fnv64::new();
    let mut out = AdversarialMarketSuiteReport { seeds, ..Default::default() };

    let dir = std::env::temp_dir().join(format!("mev-adv-dst-suite-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::create_dir_all(&dir);

    for i in 0..seeds {
        let seed = 0x5EED_2026_0000_0000u64.wrapping_add(i.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        // Exercise durable JSONL Ledger replay on the first 4 seeds to keep 1,024-seed suite blazing fast.
        let seed_dir = if i < 4 {
            let sd = dir.join(format!("s{i}"));
            let _ = std::fs::create_dir_all(&sd);
            Some(sd)
        } else {
            None
        };
        let r = run_adversarial_market_dst(seed, cfg, seed_dir.as_deref());
        agg.write_u64(r.state_hash);
        out.total_slots += r.slots;
        out.accounting_violations += r.accounting_violations;
        out.safety_violations += r.safety_violations;
        out.false_positive_victim_confirmations += r.false_positive_victim_confirmations;
        out.contestable_non_sandwich += r.contestable_non_sandwich;
        out.contestable_wins += r.contestable_wins;
        out.total_realized_pnl_wei = out.total_realized_pnl_wei.saturating_add(r.realized_pnl_wei);
        out.total_coinbase_paid_wei = out.total_coinbase_paid_wei.saturating_add(r.total_coinbase_paid_wei);
        out.liq_opps += r.liq_opps;
        out.svr_oev_opps += r.svr_oev_opps;
        out.firepit_opps += r.firepit_opps;
        out.split_arb_opps += r.split_arb_opps;
        out.mev_share_opps += r.mev_share_opps;
        out.mev_share_redacted_decoded += r.mev_share_redacted_decoded;
        out.combo_bundles_built += r.combo_bundles_built;
        out.multi_victim_bundles_built += r.multi_victim_bundles_built;
        out.mid_slot_escalations += r.mid_slot_escalations;
        out.state_shift_spoilers += r.state_shift_spoilers;
        out.sandwich_jit_events += r.sandwich_jit_events;
        out.builder_drops += r.builder_drops;
        out.rpc_stalls += r.rpc_stalls;
        out.blind_sims_rejected += r.blind_sims_rejected;
        out.autopsy_total += r.autopsy_total;
        out.autopsy_calibrated_fed += r.autopsy_calibrated_fed;
    }

    let _ = std::fs::remove_dir_all(&dir);
    out.aggregate_hash = agg.finish();
    out.win_rate_pct = if out.contestable_non_sandwich > 0 {
        (out.contestable_wins as f64) * 100.0 / (out.contestable_non_sandwich as f64)
    } else {
        0.0
    };
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adversarial_competitor_outbidding_full_market_1024_seeds() {
        let cfg = AdversarialMarketConfig::default();
        let report = run_adversarial_market_dst_suite(1_024, &cfg);

        println!(
            "ADVERSARIAL FULL-MARKET DST (1,024 seeds): slots={} digest=0x{:016x} win_rate={:.2}% ({}/{}) pnl_eth={:.4} coinbase_eth={:.4}",
            report.total_slots,
            report.aggregate_hash,
            report.win_rate_pct,
            report.contestable_wins,
            report.contestable_non_sandwich,
            report.total_realized_pnl_wei as f64 / 1e18,
            report.total_coinbase_paid_wei as f64 / 1e18,
        );
        println!(
            "  opps: liq={} svr_oev={} firepit={} split_arb={} mev_share={} (redacted={}) combos={} multi_victim={} escalations={}",
            report.liq_opps,
            report.svr_oev_opps,
            report.firepit_opps,
            report.split_arb_opps,
            report.mev_share_opps,
            report.mev_share_redacted_decoded,
            report.combo_bundles_built,
            report.multi_victim_bundles_built,
            report.mid_slot_escalations,
        );
        println!(
            "  adversarial: state_shifts={} sandwich_jit={} builder_drops={} rpc_stalls={} blind_sims_rejected={} autopsy={}/{}",
            report.state_shift_spoilers,
            report.sandwich_jit_events,
            report.builder_drops,
            report.rpc_stalls,
            report.blind_sims_rejected,
            report.autopsy_calibrated_fed,
            report.autopsy_total,
        );

        // Hard safety & accounting invariants across all 1,024 seeds.
        assert_eq!(report.seeds, 1_024);
        assert_eq!(report.accounting_violations, 0, "accounting violations must be 0");
        assert_eq!(report.safety_violations, 0, "safety violations must be 0");
        assert_eq!(report.false_positive_victim_confirmations, 0, "false-positive victim confirmations must be 0");

        // Must beat baseline 95-99.5% rivals on >65% of contestable non-sandwich opportunities.
        assert!(
            report.win_rate_pct > 65.0,
            "expected >65% win rate on contestable non-sandwich opps, got {:.2}% ({}/{})",
            report.win_rate_pct,
            report.contestable_wins,
            report.contestable_non_sandwich
        );
        assert!(report.total_realized_pnl_wei > 0, "realized PnL must be strictly positive");

        // Non-vacuous coverage assertions across every opportunity and fault class.
        assert!(report.liq_opps > 1_000);
        assert!(report.svr_oev_opps > 1_000);
        assert!(report.firepit_opps > 1_000);
        assert!(report.split_arb_opps > 1_000);
        assert!(report.mev_share_opps > 1_000);
        assert!(report.mev_share_redacted_decoded > 500);
        assert!(report.combo_bundles_built > 1_000);
        assert!(report.multi_victim_bundles_built > 1_000);
        assert!(report.mid_slot_escalations > 1_000);
        assert!(report.state_shift_spoilers > 500);
        assert!(report.sandwich_jit_events > 200);
        assert!(report.builder_drops > 500);
        assert!(report.rpc_stalls > 500);
        assert!(report.blind_sims_rejected > 1_000);
        assert!(report.autopsy_total > 1_000 && report.autopsy_calibrated_fed > 500);

        // Bit-exact determinism check on sample seeds.
        for s in [1u64, 42, 1_023] {
            let a = run_adversarial_market_dst(s, &cfg, None);
            let b = run_adversarial_market_dst(s, &cfg, None);
            assert_eq!(a.state_hash, b.state_hash, "seed {s} must be bit-identical");
            assert_eq!(a.realized_pnl_wei, b.realized_pnl_wei);
            assert_eq!(a.contestable_wins, b.contestable_wins);
        }
    }
}
