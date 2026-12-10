//! Deterministic Simulation Testing (DST) for nanoevolve.
//!
//! Seeded, replayable fault injection: agent timeouts, flaky evaluator crashes,
//! guard rejections, worktree conflicts, duplicate diffs, island migrations,
//! bandit collapse. Produces a deterministic FNV-1a digest across repeated runs.
//!
//! CLI: `nanoevolve dst --seeds N --ticks M`

use crate::{
    bandit::{DEFAULT_EXPLORATION_C, EvolutionBandits, OPERATOR_ARMS},
    pool::{ArchiveEntry, ArchivePool, AttemptClass, AttemptStats},
    util::Rng,
};
// Use these constants to verify they compile and are accessible.
const _CHECK_DEFAULT_C: f64 = DEFAULT_EXPLORATION_C;
const _CHECK_OPERATOR_ARMS: usize = OPERATOR_ARMS;

/// FNV-1a 64-bit hash accumulator.
pub struct FnvHasher(u64);

impl Default for FnvHasher {
    fn default() -> Self {
        FnvHasher(0xcbf29ce484222325)
    }
}

impl FnvHasher {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= b as u64;
            self.0 = self.0.wrapping_mul(0x100000001b3);
        }
    }

    #[inline]
    pub fn write_u64(&mut self, v: u64) {
        self.write(&v.to_le_bytes());
    }

    #[inline]
    pub fn write_f64(&mut self, v: f64) {
        self.write_u64(v.to_bits());
    }

    #[inline]
    pub fn write_u8(&mut self, v: u8) {
        self.0 ^= v as u64;
        self.0 = self.0.wrapping_mul(0x100000001b3);
    }

    pub fn finish(self) -> u64 {
        self.0
    }
}

/// Simulated fault classes for deterministic chaos injection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Fault {
    None = 0,
    AgentTimeout = 1,
    EvalCrash = 2,
    GuardReject = 3,
    WorktreeConflict = 4,
    DuplicateDiff = 5,
    IslandMigration = 6,
    BanditCollapse = 7,
}

impl Fault {
    fn sample(rng: &mut Rng) -> Self {
        match rng.below(10) {
            0 => Fault::AgentTimeout,
            1 => Fault::EvalCrash,
            2 => Fault::GuardReject,
            3 => Fault::WorktreeConflict,
            4 => Fault::DuplicateDiff,
            5 => Fault::IslandMigration,
            6 => Fault::BanditCollapse,
            _ => Fault::None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Fault::None => "none",
            Fault::AgentTimeout => "agent_timeout",
            Fault::EvalCrash => "eval_crash",
            Fault::GuardReject => "guard_reject",
            Fault::WorktreeConflict => "worktree_conflict",
            Fault::DuplicateDiff => "duplicate_diff",
            Fault::IslandMigration => "island_migration",
            Fault::BanditCollapse => "bandit_collapse",
        }
    }
}

/// Run a deterministic simulation with the given seed for `ticks` steps.
/// Returns a FNV-1a digest of all tick results.
pub fn run_seed(seed: u64, ticks: usize) -> u64 {
    let mut rng = Rng::seeded(seed);
    let mut pool = ArchivePool::new_boxed(2);
    let mut bandits = EvolutionBandits::new(2, 1);
    let mut stats = AttemptStats::new();
    let mut hasher = FnvHasher::new();

    // Insert baseline entry.
    let mut base = ArchiveEntry::EMPTY;
    base.id = 0;
    base.ok = true;
    base.score = 0.0;
    pool.insert(base);

    for tick in 0..ticks as u64 {
        let fault = Fault::sample(&mut rng);
        let island = rng.below(2);

        // Select operator via bandit (zero-alloc hot path).
        let op_idx = bandits.select_operator(tick);

        // Simulate attempt outcome based on fault injection.
        let (attempt_class, score): (AttemptClass, f64) = match fault {
            Fault::AgentTimeout => (AttemptClass::TimedOut, 0.0),
            Fault::EvalCrash => (AttemptClass::EvalFailed, 0.0),
            Fault::GuardReject => (AttemptClass::Disqualified, 0.0),
            Fault::WorktreeConflict => (AttemptClass::SetupError, 0.0),
            Fault::DuplicateDiff => (AttemptClass::Noop, 0.0),
            Fault::IslandMigration => {
                let s = rng.unit() * 0.5;
                (AttemptClass::Passed, s)
            }
            Fault::BanditCollapse => (AttemptClass::AgentError, 0.0),
            Fault::None => {
                let s = rng.unit();
                (AttemptClass::Passed, s)
            }
        };

        // Record the attempt -- Measurement-Integrity: NEVER drop from denominator.
        stats.record(attempt_class);
        stats.assert_invariants();

        // Update bandit reward.
        let reward = if attempt_class == AttemptClass::Passed { score } else { 0.0 };
        let won = attempt_class == AttemptClass::Passed && score > 0.3;
        bandits.operators.update(op_idx, reward, won);

        // Insert into pool if passed.
        if attempt_class == AttemptClass::Passed {
            let mut entry = ArchiveEntry::EMPTY;
            entry.id = (tick as u32).wrapping_add(1);
            entry.island = island as u16;
            entry.ok = true;
            entry.score = score;
            entry.operator = crate::pool::Operator::from_index(op_idx);
            pool.insert(entry);
        }

        // Hash this tick's state deterministically.
        hasher.write_u64(tick);
        hasher.write_u8(attempt_class as u8);
        hasher.write_f64(score);
        hasher.write_u64(op_idx as u64);
        hasher.write_u64(island as u64);
        hasher.write_u8(fault as u8);
        hasher.write_u64(stats.attempted);
        hasher.write_u64(stats.passed);
    }

    // Hash final aggregate state.
    hasher.write_u64(stats.attempted);
    hasher.write_u64(stats.passed);
    hasher.write_u64(stats.eval_failed);
    hasher.write_u64(stats.timed_out);
    hasher.write_u64(stats.agent_error);
    hasher.write_u64(stats.disqualified);
    hasher.write_u64(stats.noop);
    hasher.write_u64(stats.setup_error);

    hasher.finish()
}

/// Run DST with multiple seeds and XOR all digests for a single reproducible result.
pub fn run(num_seeds: usize, ticks: usize) -> u64 {
    let mut digest: u64 = 0;
    for i in 0..num_seeds {
        let seed = (i as u64).wrapping_mul(0x9e3779b97f4a7c15).wrapping_add(1);
        digest ^= run_seed(seed, ticks);
    }
    digest
}

/// Format a 64-bit digest as a 16-hex-digit string.
pub fn format_digest(d: u64) -> String {
    format!("{d:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dst_is_deterministic() {
        let d1 = run(5, 100);
        let d2 = run(5, 100);
        assert_eq!(d1, d2, "DST digest must be deterministic");
    }

    #[test]
    fn dst_different_seeds_different_digests() {
        let d1 = run_seed(1, 100);
        let d2 = run_seed(2, 100);
        assert_ne!(d1, d2, "different seeds should produce different digests");
    }

    #[test]
    fn fnv_hasher_known_value() {
        let mut h = FnvHasher::new();
        h.write(b"hello");
        assert_ne!(h.finish(), 0);
    }

    #[test]
    fn dst_attempt_stats_integrity() {
        let mut rng = Rng::seeded(42);
        let mut stats = AttemptStats::new();
        for _ in 0..50 {
            let fault = Fault::sample(&mut rng);
            let class = match fault {
                Fault::AgentTimeout => AttemptClass::TimedOut,
                Fault::EvalCrash => AttemptClass::EvalFailed,
                Fault::GuardReject => AttemptClass::Disqualified,
                Fault::WorktreeConflict => AttemptClass::SetupError,
                Fault::DuplicateDiff => AttemptClass::Noop,
                Fault::IslandMigration => AttemptClass::Passed,
                Fault::BanditCollapse => AttemptClass::AgentError,
                Fault::None => AttemptClass::Passed,
            };
            stats.record(class);
            stats.assert_invariants();
        }
        assert_eq!(stats.attempted, 50);
        assert_eq!(stats.passed + stats.failed_total(), 50);
    }

    #[test]
    fn dst_full_run_stable() {
        let d = run(10, 200);
        assert_ne!(d, 0, "digest must not be zero");
        let d2 = run(10, 200);
        assert_eq!(d, d2, "DST must be deterministic across two runs");
    }

    #[test]
    fn fault_names_nonempty() {
        let faults = [
            Fault::None,
            Fault::AgentTimeout,
            Fault::EvalCrash,
            Fault::GuardReject,
            Fault::WorktreeConflict,
            Fault::DuplicateDiff,
            Fault::IslandMigration,
            Fault::BanditCollapse,
        ];
        for f in faults {
            assert!(!f.as_str().is_empty());
        }
    }
}
