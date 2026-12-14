//! Deterministic Simulation Testing (DST) harness for the MEV bot engine.
//!
//! One seed fully determines a run: the simulated world (RPC cluster, canonical chain with reorgs,
//! Titan auction, strategy files, safety faults) and therefore the engine's every decision.
//! After EVERY tick the invariant checker runs; any violation stops the run and is reported with
//! the tick it happened on, so a failing seed is a one-line reproduction:
//!
//!   mevbot dst --seed S --ticks N      (calls run_dst(S, N, FaultConfig::heavy()))
//!
//! Layout:
//!   prng.rs         xoshiro256++ / SplitMix64 / FNV-1a
//!   fault_world.rs  clock, RPC cluster, chain, Titan builder, strategy files, safety faults
//!   engine_sim.rs   fixed-capacity BotEngineStateMachine and check_invariants
//!   pipeline_market.rs  seeded multi-venue market (V2/V3/V4/Curve/Tricrypto/Balancer/ERC-4626)
//!   pipeline_dst.rs     full pipeline DST: real graph + updater + planner + safety guard + reloader
//!                       against a chain-truth oracle, with reorgs, JIT storms and operational faults

pub mod adversarial_dst;
pub mod engine_sim;
pub mod fault_world;
pub mod live_pipeline_dst;
pub mod pipeline_dst;
pub mod pipeline_market;
pub mod prng;

pub use adversarial_dst::{
    AdversarialMarketConfig, AdversarialMarketSeedReport, AdversarialMarketSuiteReport,
    MarketOppFamily, run_adversarial_market_dst, run_adversarial_market_dst_suite,
};
pub use engine_sim::{BotEngineStateMachine, InvariantState, Violation, ViolationKind, check_invariants};
pub use fault_world::{FaultConfig, FaultWorld};
pub use pipeline_dst::{
    PipelineConfig, PipelineDstReport, PipelineDstSuiteReport, run_pipeline_dst, run_pipeline_dst_detailed, run_pipeline_dst_suite,
    verify_pipeline_determinism,
};
pub use prng::Prng;

use prng::Fnv64;

/// The whole simulation: world + engine + checker, advanced one tick at a time.
pub struct Sim {
    pub seed: u64,
    pub world: Box<FaultWorld>,
    pub engine: Box<BotEngineStateMachine>,
    pub inv: InvariantState,
    pub tick: u64,
    pub run_hash: Fnv64,
    pub violation: Option<Violation>,
}

impl Sim {
    /// All allocation happens here, once. step() allocates nothing.
    pub fn new(seed: u64, faults: FaultConfig) -> Self {
        let world = Box::new(FaultWorld::new(seed, faults));
        let engine = Box::new(BotEngineStateMachine::new(world.genesis(), faults.daily_loss_cap_wei));
        Self { seed, world, engine, inv: InvariantState::new(), tick: 0, run_hash: Fnv64::new(), violation: None }
    }

    /// Advance one tick: world events, engine tick, invariant check, state-hash fold.
    pub fn step(&mut self) -> Result<(), Violation> {
        assert!(self.violation.is_none(), "step after violation");
        self.tick += 1;
        self.world.begin_tick(self.tick);
        self.engine.tick(&mut self.world);
        let checked = check_invariants(&self.engine, &self.world, &mut self.inv);
        // The per-tick state hash covers engine and world state and chains through every prior tick.
        let engine_digest = self.engine.state_digest();
        let world_digest = self.world.state_digest();
        self.run_hash.write_u64(engine_digest);
        self.run_hash.write_u64(world_digest);
        self.run_hash.write_u64(self.tick);
        if let Err(v) = checked {
            self.violation = Some(v);
            return Err(v);
        }
        Ok(())
    }

    pub fn report(&self) -> DstReport {
        let e = &self.engine;
        let w = &self.world;
        DstReport {
            seed: self.seed,
            ticks: self.tick,
            state_hash: self.run_hash.finish(),
            blocks_processed: e.stats.blocks_processed,
            reorgs_handled: e.stats.reorgs_handled,
            max_reorg_depth: e.stats.max_reorg_depth,
            receipts_unwound: e.stats.receipts_unwound,
            bundles_sent: e.stats.bundles_sent,
            bundles_accepted: e.stats.bundles_accepted,
            bundles_rejected: e.stats.bundles_rejected,
            bundles_landed: e.ledger.landed_count,
            bundles_landed_events: e.stats.bundles_landed_events,
            bundles_missed: e.stats.bundles_missed,
            realized_pnl_wei: e.ledger.realized_pnl_wei,
            rpc_errors: e.stats.rpc_errors,
            rpc_failovers: e.stats.rpc_failovers,
            hot_reloads_applied: e.stats.hot_reloads_applied,
            hot_reloads_rejected: e.stats.hot_reloads_rejected,
            kill_switch_tripped: e.kill_switch,
            halted_ticks: e.stats.halted_ticks,
            loss_cap_ticks: e.stats.loss_cap_ticks,
            day_rollovers: e.stats.day_rollovers,
            presend_rejections: e.stats.presend_rejections,
            invariant_checks: self.inv.checks,
            violations: self.violation.is_some() as u64,
            first_violation: self.violation,
            world_blocks: w.stats.blocks_produced,
            world_reorgs: w.stats.reorgs,
            world_landed_invalidated: w.stats.landed_invalidated,
            world_late_blocks: w.stats.late_blocks,
            world_skipped_slots: w.stats.skipped_slots,
            world_base_fee_spikes: w.stats.base_fee_spikes,
            world_node_outages: w.stats.node_outages,
            world_adversarial_losses: w.stats.adversarial_losses,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DstReport {
    pub seed: u64,
    pub ticks: u64,
    /// FNV-1a 64 over every tick's engine and world state digest.
    pub state_hash: u64,
    pub blocks_processed: u64,
    pub reorgs_handled: u64,
    pub max_reorg_depth: u64,
    pub receipts_unwound: u64,
    pub bundles_sent: u64,
    pub bundles_accepted: u64,
    pub bundles_rejected: u64,
    /// Landed receipts on the canonical chain at the end of the run (reorged-out ones excluded).
    pub bundles_landed: u64,
    /// Landing events observed over the run, including ones later unwound by reorgs.
    pub bundles_landed_events: u64,
    pub bundles_missed: u64,
    pub realized_pnl_wei: i128,
    pub rpc_errors: u64,
    pub rpc_failovers: u64,
    pub hot_reloads_applied: u64,
    pub hot_reloads_rejected: u64,
    pub kill_switch_tripped: bool,
    pub halted_ticks: u64,
    pub loss_cap_ticks: u64,
    pub day_rollovers: u64,
    pub presend_rejections: u64,
    pub invariant_checks: u64,
    pub violations: u64,
    pub first_violation: Option<Violation>,
    pub world_blocks: u64,
    pub world_reorgs: u64,
    pub world_landed_invalidated: u64,
    pub world_late_blocks: u64,
    pub world_skipped_slots: u64,
    pub world_base_fee_spikes: u64,
    pub world_node_outages: u64,
    pub world_adversarial_losses: u64,
}

/// Run one deterministic simulation. Stops at the first invariant violation (reported, not panicked).
pub fn run_dst(seed: u64, ticks: u64, faults: FaultConfig) -> DstReport {
    assert!(ticks >= 1, "run_dst: ticks must be >= 1");
    let mut sim = Sim::new(seed, faults);
    for _ in 0..ticks {
        if sim.step().is_err() {
            break;
        }
    }
    sim.report()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DstSuiteReport {
    pub seed_count: u64,
    pub ticks_per_seed: u64,
    pub total_ticks: u64,
    pub failed_seeds: u64,
    pub first_failure: Option<(u64, Violation)>,
    /// Fold of every seed's state hash.
    pub aggregate_hash: u64,
    pub total_invariant_checks: u64,
    pub total_blocks_processed: u64,
    pub total_reorgs_handled: u64,
    pub max_reorg_depth: u64,
    pub total_receipts_unwound: u64,
    pub total_bundles_sent: u64,
    pub total_bundles_landed: u64,
    pub total_bundles_missed: u64,
    pub total_rpc_errors: u64,
    pub total_rpc_failovers: u64,
    pub total_hot_reloads_applied: u64,
    pub total_hot_reloads_rejected: u64,
    pub kill_switch_seeds: u64,
    pub loss_cap_seeds: u64,
    pub total_realized_pnl_wei: i128,
}

/// Seed used for suite index i (stable so a failing index is reproducible).
pub const fn suite_seed(index: u64) -> u64 {
    0x5EED_0000_0000_0000 ^ index.wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

/// Run seed_count seeds, rotating through the fault personalities (heavy, rpc_hell, reorg_storm,
/// loss_storm, calm). Callable from the CLI as mevbot dst.
pub fn run_dst_suite(seed_count: u64, ticks_per_seed: u64) -> DstSuiteReport {
    assert!(seed_count >= 1 && ticks_per_seed >= 1);
    let mut out = DstSuiteReport {
        seed_count,
        ticks_per_seed,
        total_ticks: 0,
        failed_seeds: 0,
        first_failure: None,
        aggregate_hash: 0,
        total_invariant_checks: 0,
        total_blocks_processed: 0,
        total_reorgs_handled: 0,
        max_reorg_depth: 0,
        total_receipts_unwound: 0,
        total_bundles_sent: 0,
        total_bundles_landed: 0,
        total_bundles_missed: 0,
        total_rpc_errors: 0,
        total_rpc_failovers: 0,
        total_hot_reloads_applied: 0,
        total_hot_reloads_rejected: 0,
        kill_switch_seeds: 0,
        loss_cap_seeds: 0,
        total_realized_pnl_wei: 0,
    };
    let mut agg = Fnv64::new();
    for i in 0..seed_count {
        let seed = suite_seed(i);
        let r = run_dst(seed, ticks_per_seed, FaultConfig::for_profile(i));
        agg.write_u64(r.state_hash);
        out.total_ticks += r.ticks;
        out.total_invariant_checks += r.invariant_checks;
        out.total_blocks_processed += r.blocks_processed;
        out.total_reorgs_handled += r.reorgs_handled;
        out.max_reorg_depth = out.max_reorg_depth.max(r.max_reorg_depth);
        out.total_receipts_unwound += r.receipts_unwound;
        out.total_bundles_sent += r.bundles_sent;
        out.total_bundles_landed += r.bundles_landed;
        out.total_bundles_missed += r.bundles_missed;
        out.total_rpc_errors += r.rpc_errors;
        out.total_rpc_failovers += r.rpc_failovers;
        out.total_hot_reloads_applied += r.hot_reloads_applied;
        out.total_hot_reloads_rejected += r.hot_reloads_rejected;
        out.total_realized_pnl_wei += r.realized_pnl_wei;
        if r.kill_switch_tripped {
            out.kill_switch_seeds += 1;
        }
        if r.loss_cap_ticks > 0 {
            out.loss_cap_seeds += 1;
        }
        if let Some(v) = r.first_violation {
            out.failed_seeds += 1;
            if out.first_failure.is_none() {
                out.first_failure = Some((seed, v));
            }
        }
    }
    out.aggregate_hash = agg.finish();
    out
}

// =============================================================================================
// Tests
// =============================================================================================

#[cfg(test)]
mod tests {
    use super::fault_world::*;
    use super::*;
    use crate::limits::{MAX_PENDING_BUNDLES, MAX_REORG_DEPTH};

    /// Quiet world, Titan always wins, a 4% dislocation on every head block: one bundle per block.
    fn scripted_cfg() -> FaultConfig {
        FaultConfig::quiet()
    }

    fn scripted_sim(seed: u64, cfg: FaultConfig) -> Sim {
        let mut sim = Sim::new(seed, cfg);
        sim.world.scripted.force_dislocation_every_block = true;
        sim
    }

    fn run_ticks(sim: &mut Sim, n: u64) {
        for _ in 0..n {
            if let Err(v) = sim.step() {
                panic!("invariant violation: {v:?}");
            }
        }
    }

    // ------------------------------------------------------------------ determinism

    #[test]
    fn determinism_same_seed_is_bit_exact() {
        for (seed, cfg) in [(0xC0FFEE_u64, FaultConfig::heavy()), (7, FaultConfig::reorg_storm()), (99, FaultConfig::rpc_hell())] {
            let a = run_dst(seed, 2_000, cfg);
            let b = run_dst(seed, 2_000, cfg);
            assert_eq!(a, b, "same seed must give an identical report");
            assert_eq!(a.state_hash, b.state_hash);
            assert_eq!(a.blocks_processed, b.blocks_processed);
            assert_eq!(a.reorgs_handled, b.reorgs_handled);
            assert_eq!(a.bundles_sent, b.bundles_sent);
            assert_eq!(a.bundles_landed, b.bundles_landed);
            assert_eq!(a.realized_pnl_wei, b.realized_pnl_wei);
            assert_eq!(a.violations, 0, "{a:?}");
            let c = run_dst(seed ^ 1, 2_000, cfg);
            assert_ne!(a.state_hash, c.state_hash, "different seeds should diverge");
            println!(
                "determinism seed={seed:#x}: state_hash={:#018x} blocks={} reorgs={} sent={} landed={} pnl_wei={}",
                a.state_hash, a.blocks_processed, a.reorgs_handled, a.bundles_sent, a.bundles_landed, a.realized_pnl_wei
            );
        }
    }

    #[test]
    fn determinism_holds_tick_by_tick() {
        let cfg = FaultConfig::heavy();
        let mut a = Sim::new(31337, cfg);
        let mut b = Sim::new(31337, cfg);
        for t in 0..1_000 {
            a.step().unwrap();
            b.step().unwrap();
            assert_eq!(a.engine.state_digest(), b.engine.state_digest(), "engine diverged at tick {t}");
            assert_eq!(a.world.state_digest(), b.world.state_digest(), "world diverged at tick {t}");
            assert_eq!(a.run_hash.finish(), b.run_hash.finish());
        }
    }

    // ------------------------------------------------------------------ chaos sweep

    #[test]
    fn chaos_sweep_25_seeds_x_2000_ticks() {
        const SEEDS: u64 = 25;
        const TICKS: u64 = 2_000;
        let mut total_ticks = 0u64;
        let mut checks = 0u64;
        let mut reorgs = 0u64;
        let mut max_depth = 0u64;
        let mut unwound = 0u64;
        let mut sent = 0u64;
        let mut landed = 0u64;
        let mut landed_events = 0u64;
        let mut missed = 0u64;
        let mut kill_seeds = 0u64;
        let mut cap_seeds = 0u64;
        let mut rejected_reloads = 0u64;
        let mut applied_reloads = 0u64;
        let mut failovers = 0u64;
        let mut rpc_errors = 0u64;
        let mut world_reorgs = 0u64;
        let mut invalidated = 0u64;
        let mut outages = 0u64;
        let mut spikes = 0u64;
        let mut late = 0u64;
        let mut skipped = 0u64;
        let mut advloss = 0u64;
        let mut presend_rej = 0u64;
        let mut rollovers = 0u64;
        for i in 0..SEEDS {
            let seed = suite_seed(i);
            let cfg = FaultConfig::for_profile(i);
            let r = run_dst(seed, TICKS, cfg);
            assert_eq!(r.violations, 0, "seed idx {i} ({seed:#x}) violated: {:?}", r.first_violation);
            assert_eq!(r.ticks, TICKS);
            total_ticks += r.ticks;
            checks += r.invariant_checks;
            reorgs += r.reorgs_handled;
            max_depth = max_depth.max(r.max_reorg_depth);
            unwound += r.receipts_unwound;
            sent += r.bundles_sent;
            landed += r.bundles_landed;
            landed_events += r.bundles_landed_events;
            missed += r.bundles_missed;
            kill_seeds += r.kill_switch_tripped as u64;
            cap_seeds += (r.loss_cap_ticks > 0) as u64;
            rejected_reloads += r.hot_reloads_rejected;
            applied_reloads += r.hot_reloads_applied;
            failovers += r.rpc_failovers;
            rpc_errors += r.rpc_errors;
            world_reorgs += r.world_reorgs;
            invalidated += r.world_landed_invalidated;
            outages += r.world_node_outages;
            spikes += r.world_base_fee_spikes;
            late += r.world_late_blocks;
            skipped += r.world_skipped_slots;
            advloss += r.world_adversarial_losses;
            presend_rej += r.presend_rejections;
            rollovers += r.day_rollovers;
            println!(
                "  seed[{i:>2}] {:>11} hash={:#018x} blocks={:>4} reorgs={:>3} (max {:>2}) sent={:>4} landed={:>4} missed={:>4} pnl_eth={:>9.4} kill={} cap_ticks={:>4}",
                profile_name(i),
                r.state_hash,
                r.blocks_processed,
                r.reorgs_handled,
                r.max_reorg_depth,
                r.bundles_sent,
                r.bundles_landed,
                r.bundles_missed,
                r.realized_pnl_wei as f64 / 1e18,
                r.kill_switch_tripped,
                r.loss_cap_ticks
            );
        }
        println!("CHAOS SWEEP: seeds={SEEDS} ticks/seed={TICKS} total_ticks={total_ticks} invariant_checks={checks} violations=0");
        println!(
            "  engine: reorgs_handled={reorgs} max_depth={max_depth} receipts_unwound={unwound} sent={sent} landed(final)={landed} landed_events={landed_events} missed={missed} presend_rejections={presend_rej} day_rollovers={rollovers}"
        );
        println!(
            "  faults: world_reorgs={world_reorgs} landed_invalidated={invalidated} node_outages={outages} base_fee_spikes={spikes} late_blocks={late} skipped_slots={skipped} adversarial_losses={advloss}"
        );
        println!("  rpc: errors={rpc_errors} failovers={failovers}; hot_reload applied={applied_reloads} rejected={rejected_reloads}; kill_switch_seeds={kill_seeds} loss_cap_seeds={cap_seeds}");
        assert_eq!(total_ticks, 50_000);
        assert_eq!(checks, 50_000);
        // The sweep must actually exercise the faults, not pass vacuously.
        assert!(reorgs >= 100, "reorgs_handled={reorgs}");
        assert!(max_depth >= 6, "max_depth={max_depth}");
        assert!(unwound >= 20, "receipts_unwound={unwound}");
        assert!(invalidated >= 20);
        assert!(landed >= 500, "landed={landed}");
        assert!(missed >= 200, "missed={missed}");
        assert!(rejected_reloads >= 50 && applied_reloads >= 50);
        assert!(failovers >= 100 && rpc_errors >= 1_000);
        assert!(outages >= 10);
        assert!(spikes >= 20 && late >= 100 && skipped >= 20);
        assert!(kill_seeds >= 1, "kill switch must trip in at least one seed");
        assert!(cap_seeds >= 1, "loss cap must trip in at least one seed");
        assert!(advloss >= 10);
    }

    /// Every fault class cranked far past realistic levels at once.
    #[test]
    fn chaos_brutal_everything_at_once() {
        let mut c = FaultConfig::heavy();
        c.rpc_timeout_bps = 2_500;
        c.rpc_disconnect_bps = 2_000;
        c.rpc_corrupt_json_bps = 1_500;
        c.rpc_rate_limit_bps = 1_500;
        c.rpc_node_down_bps = 400;
        c.rpc_stale_head_bps = 2_000;
        c.rpc_down_max_ticks = 30;
        c.late_block_bps = 3_000;
        c.skipped_slot_bps = 1_500;
        c.reorg_1_bps = 2_000;
        c.reorg_2_bps = 1_500;
        c.reorg_deep_bps = 1_000;
        c.base_fee_spike_bps = 1_000;
        c.foreign_tx_bps = 1_000;
        c.bundle_net_error_bps = 2_000;
        c.bundle_malformed_bps = 1_500;
        c.bundle_late_reject_bps = 1_500;
        c.bundle_ack_lost_bps = 2_000;
        c.titan_win_bps = 6_000;
        c.rival_outbid_bps = 2_000;
        c.strategy_valid_bps = 1_500;
        c.strategy_corrupt_bps = 3_000;
        c.kill_switch_bps = 0;
        c.adversarial_loss_bps = 500;
        c.validate();
        for seed in 0..10u64 {
            let r = run_dst(0xB007 + seed, 2_000, c);
            assert_eq!(r.violations, 0, "seed {seed}: {:?}", r.first_violation);
            assert_eq!(r.ticks, 2_000);
        }
    }

    /// Long soak: 400 seeds x 2,000 ticks. Run with: cargo test --release --lib dst -- --ignored
    #[test]
    #[ignore]
    fn chaos_soak_400_seeds() {
        let r = run_dst_suite(400, 2_000);
        println!("SOAK: {r:?}");
        assert_eq!(r.failed_seeds, 0, "{:?}", r.first_failure);
        assert_eq!(r.total_ticks, 800_000);
    }

    fn profile_name(i: u64) -> &'static str {
        match i % 5 {
            0 => "heavy",
            1 => "rpc_hell",
            2 => "reorg_storm",
            3 => "loss_storm",
            _ => "calm",
        }
    }

    #[test]
    fn suite_entrypoint_runs_and_is_deterministic() {
        let a = run_dst_suite(5, 400);
        let b = run_dst_suite(5, 400);
        assert_eq!(a, b);
        assert_eq!(a.failed_seeds, 0, "{:?}", a.first_failure);
        assert_eq!(a.total_ticks, 2_000);
        assert_eq!(a.seed_count, 5);
        assert!(a.total_blocks_processed > 1_000);
    }

    // ------------------------------------------------------------------ focused scenarios

    #[test]
    fn scenario_deep_6_block_reorg_unwinds_landed_bundle_and_recovers_nonce() {
        let mut sim = scripted_sim(11, scripted_cfg());
        run_ticks(&mut sim, 8);
        // One bundle landed per block 2..=8 (sent at tick t, lands at block t+1).
        assert_eq!(sim.engine.ledger.landed_count, 7, "steady state: a landing per block");
        assert_eq!(sim.engine.ledger.committed_txs, 7);
        let pnl_before = sim.engine.ledger.realized_pnl_wei;
        assert!(pnl_before > 0);
        assert_eq!(sim.world.chain.committed_through(sim.world.chain.head_number()), Some(7));
        assert_eq!(sim.engine.pending_len, 1, "the bundle for block 9 is in flight");
        let in_flight_nonce = sim.engine.pending[0].nonce;
        assert_eq!(in_flight_nonce, 7);

        // Deep 6-block reorg replaces blocks 3..=8; 6 landed bundles are invalidated.
        sim.world.script_reorg(6);
        run_ticks(&mut sim, 1);
        assert_eq!(sim.world.stats.reorgs, 1);
        assert_eq!(sim.world.stats.max_reorg_depth, 6);
        assert_eq!(sim.world.stats.landed_invalidated, 6);
        assert_eq!(sim.engine.stats.reorgs_handled, 1);
        assert_eq!(sim.engine.stats.max_reorg_depth, 6, "engine unwound exactly 6 blocks");
        assert_eq!(sim.engine.stats.receipts_unwound, 6);
        // Only block 2's landing survives; PnL and nonce are rolled back to match the canonical chain exactly.
        assert_eq!(sim.engine.ledger.landed_count, 1);
        assert_eq!(sim.engine.ledger.committed_txs, 1);
        assert_eq!(sim.world.chain.committed_through(sim.world.chain.head_number()), Some(1));
        assert!(sim.engine.ledger.realized_pnl_wei < pnl_before);
        assert_eq!(sim.engine.ledger.realized_pnl_wei, sim.world.chain.pnl_through(sim.world.chain.head_number()).unwrap());
        assert!(sim.engine.caught_up);
        // The in-flight bundle carried nonce 7 against a canonical nonce of 1: a gap, so it cannot land.
        assert_eq!(sim.world.stats.drop_nonce_gap, 1);

        // Recovery: the engine re-derives its nonce from the canonical chain and keeps landing.
        let landed_after_reorg = sim.engine.ledger.landed_count;
        run_ticks(&mut sim, 12);
        assert!(sim.engine.ledger.landed_count >= landed_after_reorg + 8);
        assert_eq!(
            sim.engine.ledger.committed_txs,
            sim.world.chain.committed_through(sim.engine.head().number).unwrap()
        );
        assert_eq!(sim.engine.stats.nonce_resyncs, 0);
        println!(
            "deep reorg: unwound={} nonce 7 -> 1 -> {} pnl_eth {:.4} -> {:.4}",
            sim.engine.stats.receipts_unwound,
            sim.engine.ledger.committed_txs,
            pnl_before as f64 / 1e18,
            sim.engine.ledger.realized_pnl_wei as f64 / 1e18
        );
    }

    #[test]
    fn scenario_max_depth_reorg_is_handled_within_one_tick() {
        let mut sim = scripted_sim(12, scripted_cfg());
        run_ticks(&mut sim, MAX_REORG_DEPTH as u64 + 6);
        sim.world.script_reorg(MAX_REORG_DEPTH);
        run_ticks(&mut sim, 1);
        assert_eq!(sim.engine.stats.max_reorg_depth, MAX_REORG_DEPTH as u64);
        assert!(sim.engine.caught_up);
        assert_eq!(sim.engine.stats.deep_reorg_fatal, 0);
        run_ticks(&mut sim, 10);
    }

    #[test]
    fn scenario_daily_loss_cap_trip_halts_all_subsequent_sends() {
        let mut cfg = scripted_cfg();
        cfg.daily_loss_cap_wei = ETH;
        let mut sim = scripted_sim(13, cfg);
        sim.world.scripted.loss_every_wei = Some(600_000_000_000_000_000);
        run_ticks(&mut sim, 6);
        // Landing 1: -0.6 ETH (sends continue); landing 2: -1.2 ETH (cap tripped, halted).
        assert_eq!(sim.world.stats.landed, 2);
        assert!(sim.engine.loss_cap_tripped());
        assert!(sim.engine.daily_pnl_wei <= -(ETH as i128));
        let sent_at_trip = sim.engine.stats.bundles_sent;
        assert_eq!(sent_at_trip, 2, "no third bundle may ever be sent");
        run_ticks(&mut sim, 200);
        assert_eq!(sim.engine.stats.bundles_sent, sent_at_trip, "sends after the trip: zero");
        assert!(sim.engine.stats.loss_cap_ticks >= 190);
        assert!(!sim.engine.kill_switch, "the cap halts sending without tripping the kill switch");
        assert_eq!(sim.world.stats.submits, sent_at_trip);
        println!("loss cap: tripped at {} sends, daily_pnl={:.3} ETH, 200 further ticks sent 0", sent_at_trip, sim.engine.daily_pnl_wei as f64 / 1e18);
    }

    #[test]
    fn scenario_kill_switch_trip_halts_all_sends() {
        let mut sim = scripted_sim(14, scripted_cfg());
        run_ticks(&mut sim, 20);
        let sent_before = sim.engine.stats.bundles_sent;
        assert!(sent_before >= 15);
        sim.world.script_kill_switch();
        run_ticks(&mut sim, 1);
        assert_eq!(sim.world.kill_set_tick, Some(21));
        assert!(sim.engine.kill_switch);
        assert_eq!(sim.engine.sends_len, 0, "not even in the tick the switch flips");
        run_ticks(&mut sim, 100);
        assert_eq!(sim.engine.stats.bundles_sent, sent_before, "zero sends after the kill switch");
        assert_eq!(sim.engine.stats.kill_switch_trips, 1);
        // The engine still tracks the chain (reconciliation continues while halted).
        assert_eq!(sim.engine.head().number, sim.world.chain.head_number());
        assert_eq!(sim.engine.pending_len, 0);
    }

    #[test]
    fn scenario_all_rpcs_down_then_recovery() {
        let mut sim = scripted_sim(15, scripted_cfg());
        run_ticks(&mut sim, 10);
        let head_before = sim.engine.head().number;
        let sent_before = sim.engine.stats.bundles_sent;
        sim.world.script_all_rpcs_down(20);
        run_ticks(&mut sim, 20);
        // Blind: the engine cannot see heads, so it does not send, and it knows it is not caught up.
        assert!(!sim.engine.caught_up);
        assert_eq!(sim.engine.head().number, head_before);
        assert_eq!(sim.engine.stats.bundles_sent, sent_before);
        assert_eq!(sim.world.chain.head_number(), head_before + 20);
        assert!(sim.engine.stats.head_poll_failures >= 20);
        // Recovery: nodes come back, the engine catches up all 20 missed blocks and resumes sending.
        run_ticks(&mut sim, 1);
        assert_eq!(sim.world.stats.node_recoveries, 3);
        assert!(sim.engine.caught_up);
        assert_eq!(sim.engine.head().number, sim.world.chain.head_number());
        run_ticks(&mut sim, 10);
        assert!(sim.engine.stats.bundles_sent > sent_before + 5);
        assert!(sim.engine.stats.bundles_landed_events > sent_before - 2);
        assert_eq!(sim.engine.ledger.committed_txs, sim.world.chain.committed_through(sim.engine.head().number).unwrap());
    }

    #[test]
    fn scenario_rpc_failover_when_preferred_node_dies() {
        let mut sim = scripted_sim(16, scripted_cfg());
        run_ticks(&mut sim, 5);
        assert_eq!(sim.engine.active_node, 0);
        sim.world.nodes[0].down_until_tick = 1_000;
        sim.world.nodes[0].was_down = true;
        run_ticks(&mut sim, 20);
        assert_ne!(sim.engine.active_node, 0, "engine must fail over away from the dead node");
        assert!(sim.engine.stats.rpc_failovers >= 1);
        assert!(sim.engine.caught_up);
        assert!(sim.engine.stats.bundles_landed_events >= 15, "trading continues on the surviving nodes");
    }

    #[test]
    fn scenario_stale_nodes_never_fool_the_engine() {
        let mut cfg = FaultConfig::quiet();
        cfg.rpc_stale_head_bps = 2_500;
        let mut sim = scripted_sim(17, cfg);
        run_ticks(&mut sim, 400);
        assert!(sim.world.stats.stale_episodes > 30);
        assert!(sim.engine.stats.stale_head_detections > 0);
        assert!(sim.engine.stats.bundles_landed_events > 250);
    }

    #[test]
    fn scenario_hot_reload_corrupt_file_keeps_previous_good_strategy() {
        let mut cfg = FaultConfig::quiet();
        cfg.strategy_valid_bps = 800;
        cfg.strategy_corrupt_bps = 4_000;
        let mut sim = scripted_sim(18, cfg);
        let mut last_version = sim.engine.strategy.version;
        let mut rejected_seen = 0;
        for _ in 0..600 {
            let rej_before = sim.engine.stats.hot_reloads_rejected;
            let before = sim.engine.strategy;
            run_ticks(&mut sim, 1);
            if sim.engine.stats.hot_reloads_rejected > rej_before {
                rejected_seen += 1;
                assert_eq!(sim.engine.strategy, before, "a corrupt file must leave the strategy untouched");
            }
            assert!(sim.engine.strategy.is_valid());
            assert!(sim.engine.strategy.version >= last_version, "version never regresses");
            last_version = sim.engine.strategy.version;
        }
        assert!(rejected_seen > 100);
        assert!(sim.engine.stats.hot_reloads_applied > 20);
        assert_eq!(sim.engine.strategy.version, sim.world.last_valid_version);
        assert_eq!(sim.world.stats.strategy_valid_offered, sim.engine.stats.hot_reloads_applied);
        assert_eq!(sim.world.stats.strategy_corrupt_offered, sim.engine.stats.hot_reloads_rejected);
    }

    #[test]
    fn scenario_builder_faults_keep_nonces_exactly_reconciled() {
        let mut cfg = FaultConfig::quiet();
        cfg.bundle_net_error_bps = 800;
        cfg.bundle_malformed_bps = 600;
        cfg.bundle_late_reject_bps = 600;
        cfg.bundle_ack_lost_bps = 1_000;
        cfg.titan_win_bps = 5_500;
        cfg.rival_outbid_bps = 3_000;
        cfg.foreign_tx_bps = 800;
        cfg.late_block_bps = 1_500;
        let mut sim = scripted_sim(19, cfg);
        run_ticks(&mut sim, 1_500);
        let ws = sim.world.stats;
        assert!(ws.submit_net_errors > 0 && ws.submit_malformed > 0 && ws.submit_late > 0 && ws.submit_ack_lost > 0);
        assert!(ws.miss_non_titan > 0 && ws.miss_outbid > 0 && ws.miss_late_target > 0);
        assert!(ws.foreign_txs > 20, "external nonce use must happen");
        assert!(ws.landed > 200);
        // Foreign txs push canonical nonces past ours: the engine's receipts still reconcile exactly.
        assert_eq!(sim.engine.ledger.committed_txs, sim.world.chain.committed_through(sim.engine.head().number).unwrap());
        assert!(sim.engine.stats.bundles_unknown_ack > 0);
    }

    #[test]
    fn scenario_base_fee_spike_blocks_unprofitable_sends() {
        let mut cfg = FaultConfig::quiet();
        cfg.base_fee_spike_bps = 2_500;
        let mut sim = scripted_sim(20, cfg);
        run_ticks(&mut sim, 600);
        assert!(sim.world.stats.base_fee_spikes > 50);
        assert!(sim.engine.stats.presend_rejections > 0, "spiked gas must make the pre-send sim reject");
        assert!(sim.engine.stats.bundles_sent > 0);
    }

    // ------------------------------------------------------------------ the checker itself must bite

    fn warmed_sim() -> Sim {
        let mut sim = scripted_sim(21, scripted_cfg());
        run_ticks(&mut sim, 10);
        assert!(sim.engine.ledger.landed_count > 0);
        sim
    }

    #[test]
    fn checker_detects_pnl_corruption() {
        let mut sim = warmed_sim();
        sim.engine.ledger.realized_pnl_wei += 1;
        let v = check_invariants(&sim.engine, &sim.world, &mut sim.inv).unwrap_err();
        assert_eq!(v.kind, ViolationKind::LedgerPnlMismatch);
    }

    #[test]
    fn checker_detects_nonce_corruption() {
        let mut sim = warmed_sim();
        sim.engine.ledger.committed_txs += 1;
        sim.engine.ledger.finalized_txs += 1;
        let v = check_invariants(&sim.engine, &sim.world, &mut sim.inv).unwrap_err();
        assert_eq!(v.kind, ViolationKind::NonceMismatch);
    }

    #[test]
    fn checker_detects_overflowing_buffers() {
        let mut sim = warmed_sim();
        sim.engine.pending_len = MAX_PENDING_BUNDLES + 1;
        assert_eq!(check_invariants(&sim.engine, &sim.world, &mut sim.inv).unwrap_err().kind, ViolationKind::PendingOverflow);
        let mut sim = warmed_sim();
        sim.engine.buffer_len = MAX_REORG_DEPTH + 1;
        assert_eq!(check_invariants(&sim.engine, &sim.world, &mut sim.inv).unwrap_err().kind, ViolationKind::ReorgBufferOverflow);
    }

    #[test]
    fn checker_detects_sends_while_halted_or_unprofitable() {
        let mut sim = warmed_sim();
        assert!(sim.engine.sends_len > 0);
        sim.engine.sends[0].kill_switch = true;
        assert_eq!(check_invariants(&sim.engine, &sim.world, &mut sim.inv).unwrap_err().kind, ViolationKind::SendWhileHalted);

        let mut sim = warmed_sim();
        sim.engine.sends[0].daily_pnl_wei = -(sim.engine.loss_cap_wei as i128);
        assert_eq!(check_invariants(&sim.engine, &sim.world, &mut sim.inv).unwrap_err().kind, ViolationKind::SendWhileHalted);

        let mut sim = warmed_sim();
        sim.engine.sends[0].sim_net_profit_wei = 0;
        assert_eq!(check_invariants(&sim.engine, &sim.world, &mut sim.inv).unwrap_err().kind, ViolationKind::SendNonPositiveProfit);

        let mut sim = warmed_sim();
        sim.world.kill_flag = true;
        sim.world.kill_set_tick = Some(sim.world.tick);
        assert_eq!(check_invariants(&sim.engine, &sim.world, &mut sim.inv).unwrap_err().kind, ViolationKind::SendAfterKillFlag);
    }

    #[test]
    fn checker_detects_unvalidated_strategy() {
        let mut sim = warmed_sim();
        sim.engine.strategy.bid_bps = 10_001;
        assert_eq!(check_invariants(&sim.engine, &sim.world, &mut sim.inv).unwrap_err().kind, ViolationKind::StrategyInvalid);
    }

    #[test]
    fn checker_passes_on_clean_state() {
        let mut sim = warmed_sim();
        check_invariants(&sim.engine, &sim.world, &mut sim.inv).unwrap();
        assert!(sim.inv.synced_ticks > 0);
    }

    #[test]
    fn config_presets_are_valid() {
        for c in [
            FaultConfig::quiet(),
            FaultConfig::calm(),
            FaultConfig::heavy(),
            FaultConfig::rpc_hell(),
            FaultConfig::reorg_storm(),
            FaultConfig::loss_storm(),
        ] {
            c.validate();
        }
    }
}
