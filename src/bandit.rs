//! TigerStyle statically allocated UCB1 multi-armed bandits.
//!
//! Zero heap allocations on all selection and update paths. Fixed compile-time capacity
//! `MAX_ARMS = 64` with strict invariant assertions on every transition.

pub const MAX_ARMS: usize = 64;
pub const MAX_ISLAND_ARMS: usize = 32;
pub const OPERATOR_ARMS: usize = 4;
pub const DEFAULT_EXPLORATION_C: f64 = 1.4142135623730951;

#[derive(Clone, Copy, Debug)]
pub struct ArmStats {
    pub pulls: u64,
    pub reward_sum: f64,
    pub reward_sq_sum: f64,
    pub wins: u64,
    pub weight: f64,
    pub enabled: bool,
}

impl ArmStats {
    pub const EMPTY: Self = Self {
        pulls: 0,
        reward_sum: 0.0,
        reward_sq_sum: 0.0,
        wins: 0,
        weight: 1.0,
        enabled: false,
    };

    #[inline]
    pub fn mean(&self) -> f64 {
        if self.pulls == 0 {
            0.0
        } else {
            self.reward_sum / (self.pulls as f64)
        }
    }
}

/// Fixed-capacity UCB1 bandit with zero heap allocation.
#[derive(Clone, Copy, Debug)]
pub struct UcbBandit {
    arms: [ArmStats; MAX_ARMS],
    arm_count: usize,
    total_pulls: u64,
    exploration_c: f64,
}

impl UcbBandit {
    pub fn new(arm_count: usize, exploration_c: f64) -> Self {
        assert!(arm_count >= 1 && arm_count <= MAX_ARMS, "arm_count {arm_count} out of 1..={MAX_ARMS}");
        assert!(exploration_c >= 0.0 && exploration_c.is_finite(), "invalid exploration_c {exploration_c}");
        let mut arms = [ArmStats::EMPTY; MAX_ARMS];
        for arm in arms.iter_mut().take(arm_count) {
            arm.enabled = true;
            arm.weight = 1.0;
        }
        Self { arms, arm_count, total_pulls: 0, exploration_c }
    }

    #[inline]
    pub fn arm_count(&self) -> usize {
        self.arm_count
    }

    #[inline]
    pub fn total_pulls(&self) -> u64 {
        self.total_pulls
    }

    #[inline]
    pub fn arm(&self, idx: usize) -> &ArmStats {
        assert!(idx < self.arm_count, "arm index {idx} >= arm_count {}", self.arm_count);
        &self.arms[idx]
    }

    pub fn set_weight(&mut self, idx: usize, weight: f64) {
        assert!(idx < self.arm_count, "arm index {idx} >= arm_count {}", self.arm_count);
        assert!(weight > 0.0 && weight.is_finite(), "weight must be finite and positive");
        self.arms[idx].weight = weight;
    }

    pub fn set_enabled(&mut self, idx: usize, enabled: bool) {
        assert!(idx < self.arm_count, "arm index {idx} >= arm_count {}", self.arm_count);
        self.arms[idx].enabled = enabled;
    }

    /// Selects an enabled arm using UCB1 with zero heap allocation.
    /// Cold arms (`pulls == 0`) are explored first using deterministic rotation from `tie_break`.
    pub fn select(&self, tie_break: u64) -> Option<usize> {
        let start = (tie_break as usize) % self.arm_count;
        // 1. Explore any enabled arm with zero pulls first.
        for offset in 0..self.arm_count {
            let i = (start + offset) % self.arm_count;
            let a = &self.arms[i];
            if a.enabled && a.pulls == 0 {
                return Some(i);
            }
        }
        // 2. UCB1 score across enabled arms.
        let ln_total = ((self.total_pulls.max(1)) as f64).ln();
        let mut best_idx: Option<usize> = None;
        let mut best_ucb = f64::NEG_INFINITY;
        for offset in 0..self.arm_count {
            let i = (start + offset) % self.arm_count;
            let a = &self.arms[i];
            if !a.enabled {
                continue;
            }
            assert!(a.pulls > 0);
            let mean = a.mean();
            let bonus = self.exploration_c * (ln_total / (a.pulls as f64)).sqrt();
            let ucb = (mean + bonus) * a.weight;
            assert!(ucb.is_finite(), "non-finite UCB score");
            if best_idx.is_none() || ucb > best_ucb {
                best_idx = Some(i);
                best_ucb = ucb;
            }
        }
        best_idx
    }

    /// Records a bounded reward in `[0.0, 1.0]` (clamped if needed) for arm `idx`.
    pub fn update(&mut self, idx: usize, reward: f64, won: bool) {
        assert!(idx < self.arm_count, "arm index {idx} >= arm_count {}", self.arm_count);
        assert!(reward.is_finite(), "bandit reward must be finite");
        let r = reward.clamp(0.0, 1.0);
        let a = &mut self.arms[idx];
        a.pulls = a.pulls.checked_add(1).expect("arm pull overflow");
        a.reward_sum += r;
        a.reward_sq_sum += r * r;
        if won {
            a.wins = a.wins.checked_add(1).expect("arm win overflow");
        }
        self.total_pulls = self.total_pulls.checked_add(1).expect("total pull overflow");
        self.assert_invariants();
    }

    pub fn assert_invariants(&self) {
        assert!(self.arm_count >= 1 && self.arm_count <= MAX_ARMS);
        let mut sum_pulls: u64 = 0;
        for i in 0..self.arm_count {
            let a = &self.arms[i];
            assert!(a.wins <= a.pulls, "arm {i}: wins {} > pulls {}", a.wins, a.pulls);
            assert!(a.reward_sum.is_finite() && a.reward_sum >= 0.0);
            assert!(a.reward_sq_sum.is_finite() && a.reward_sq_sum >= 0.0);
            sum_pulls = sum_pulls.checked_add(a.pulls).expect("pull sum overflow");
        }
        assert_eq!(sum_pulls, self.total_pulls, "bandit total_pulls mismatch");
    }
}

/// Hierarchical statically allocated UCB1 bandits across islands, models, and operators.
#[derive(Clone, Copy, Debug)]
pub struct EvolutionBandits {
    pub islands: UcbBandit,
    pub models: UcbBandit,
    pub operators: UcbBandit,
}

impl EvolutionBandits {
    pub fn new(island_count: usize, model_count: usize) -> Self {
        assert!(island_count >= 1 && island_count <= MAX_ISLAND_ARMS, "island_count {island_count} out of 1..={MAX_ISLAND_ARMS}");
        assert!(model_count >= 1 && model_count <= MAX_ARMS, "model_count {model_count} out of 1..={MAX_ARMS}");
        Self {
            islands: UcbBandit::new(island_count, DEFAULT_EXPLORATION_C),
            models: UcbBandit::new(model_count, DEFAULT_EXPLORATION_C),
            operators: UcbBandit::new(OPERATOR_ARMS, DEFAULT_EXPLORATION_C),
        }
    }

    #[inline]
    pub fn select_island(&self, tie_break: u64) -> usize {
        self.islands.select(tie_break).expect("at least one island enabled")
    }

    #[inline]
    pub fn select_model(&self, tie_break: u64) -> Option<usize> {
        self.models.select(tie_break)
    }

    #[inline]
    pub fn select_operator(&self, tie_break: u64) -> usize {
        self.operators.select(tie_break).expect("at least one operator enabled")
    }

    pub fn update_all(&mut self, island: usize, model: usize, operator: usize, reward: f64, won: bool) {
        self.islands.update(island, reward, won);
        self.models.update(model, reward, won);
        self.operators.update(operator, reward, won);
    }

    pub fn assert_invariants(&self) {
        self.islands.assert_invariants();
        self.models.assert_invariants();
        self.operators.assert_invariants();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ucb1_converges_to_best_arm() {
        let mut b = UcbBandit::new(4, DEFAULT_EXPLORATION_C);
        for tick in 0..400u64 {
            let arm = b.select(tick).unwrap();
            let reward = match arm {
                2 => 0.9,
                1 => 0.4,
                _ => 0.1,
            };
            b.update(arm, reward, arm == 2);
        }
        assert!(b.arm(2).pulls > b.arm(0).pulls * 3);
        assert!(b.arm(2).pulls > b.arm(1).pulls * 2);
        b.assert_invariants();
    }
}
