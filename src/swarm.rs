//! Adaptive swarm size: how many agents the next wave gets, scheduled like a learning rate.
//!
//! A wave that raises the best by at least grow_above_pct earns a bigger next wave (times grow, up
//! to max): while the search keeps finding gains, more parallel samples find more of them. A wave
//! that gains less than shrink_below_pct, patience waves in a row, shrinks the next one (times
//! shrink, down to min), so a stalled search stops burning agents. Gains in between hold the size.
//!
//! When the optimizer rotation switches to a fresh optimizer, the plateau belonged to the old one, so
//! the size is not shrunk: it holds, or restarts at initial with restart_on_switch (a warm restart,
//! as in SGDR). budget_agents caps the agents the schedule may launch in all.
//!
//! The state is a small JSON file next to the program database (work_dir/swarm.json).

use serde::{Deserialize, Serialize};

#[derive(Deserialize, Clone, Debug)]
pub struct SwarmConfig {
    #[serde(default = "d_initial")]
    pub initial: usize,
    #[serde(default = "d_min")]
    pub min: usize,
    #[serde(default = "d_max")]
    pub max: usize,
    /// Factor applied after a wave that gained at least grow_above_pct.
    #[serde(default = "d_grow")]
    pub grow: f64,
    /// Factor applied after patience waves that each gained under shrink_below_pct.
    #[serde(default = "d_shrink")]
    pub shrink: f64,
    #[serde(default = "d_grow_above")]
    pub grow_above_pct: f64,
    #[serde(default = "d_shrink_below")]
    pub shrink_below_pct: f64,
    #[serde(default = "d_patience")]
    pub patience: usize,
    #[serde(default)]
    pub restart_on_switch: bool,
    /// Most agents the schedule launches over the whole run; 0 means no cap.
    #[serde(default)]
    pub budget_agents: usize,
}

fn d_initial() -> usize {
    3
}
fn d_min() -> usize {
    2
}
fn d_max() -> usize {
    12
}
fn d_grow() -> f64 {
    2.0
}
fn d_shrink() -> f64 {
    0.5
}
fn d_grow_above() -> f64 {
    1.0
}
fn d_shrink_below() -> f64 {
    0.25
}
fn d_patience() -> usize {
    1
}

impl Default for SwarmConfig {
    fn default() -> Self {
        serde_json::from_str("{}").expect("swarm defaults")
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Wave {
    /// Programs with this ID or larger, and below the next wave's first_id, belong to the wave.
    pub first_id: usize,
    pub size: usize,
    pub best_before: f64,
    #[serde(default)]
    pub optimizer: String,
    pub reason: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct State {
    pub waves: Vec<Wave>,
    /// Waves in a row that gained under shrink_below_pct since the last resize.
    #[serde(default)]
    pub flat: usize,
}

/// What the schedule needs to know about an evaluated program.
#[derive(Clone, Debug)]
pub struct Rec {
    pub id: usize,
    pub ok: bool,
    pub score: f64,
}

fn best_upto(recs: &[Rec], below: usize) -> f64 {
    recs.iter().filter(|r| r.ok && r.id < below).map(|r| r.score).fold(f64::NEG_INFINITY, f64::max)
}

fn best_all(recs: &[Rec]) -> f64 {
    best_upto(recs, usize::MAX)
}

impl State {
    pub fn last_size(&self, cfg: &SwarmConfig) -> usize {
        self.waves.last().map_or(cfg.initial, |w| w.size)
    }
    pub fn launched(&self) -> usize {
        self.waves.iter().map(|w| w.size).sum()
    }
}

/// Size of the next wave, and why. switched is true when the rotation starts a fresh optimizer.
/// Returns 0 when the agent budget is spent.
pub fn next_size(cfg: &SwarmConfig, state: &mut State, recs: &[Rec], switched: bool) -> (usize, String) {
    let lo = cfg.min.max(1);
    let clamp = |n: usize| n.clamp(lo, cfg.max.max(lo));
    let (size, reason) = match state.waves.last() {
        None => (clamp(cfg.initial), format!("first wave: {} agents", clamp(cfg.initial))),
        Some(w) => {
            let before = if w.best_before.is_finite() { w.best_before } else { best_upto(recs, w.first_id) };
            let now = best_all(recs);
            let gain = if before > 0.0 && now.is_finite() { (now / before - 1.0) * 100.0 } else { 0.0 };
            let ran = recs.iter().filter(|r| r.id >= w.first_id).count();
            if ran < w.size && !switched {
                // Judging a wave before its results are in would read missing results as a plateau.
                (clamp(w.size), format!("last wave incomplete ({ran} of {} results in): holding {} agents", w.size, w.size))
            } else if switched {
                state.flat = 0;
                if cfg.restart_on_switch {
                    (clamp(cfg.initial), format!("optimizer switched: warm restart at {} agents", clamp(cfg.initial)))
                } else {
                    (clamp(w.size), format!("optimizer switched: holding {} agents (the plateau was the old optimizer's)", clamp(w.size)))
                }
            } else if gain >= cfg.grow_above_pct {
                state.flat = 0;
                let n = clamp(((w.size as f64) * cfg.grow).ceil() as usize);
                (n, format!("last wave gained {gain:.2}% (>= {}%): {} -> {n} agents", cfg.grow_above_pct, w.size))
            } else if gain < cfg.shrink_below_pct {
                state.flat += 1;
                if state.flat >= cfg.patience.max(1) {
                    state.flat = 0;
                    let n = clamp(((w.size as f64) * cfg.shrink).floor() as usize);
                    (n, format!("last wave gained {gain:.2}% (< {}%): {} -> {n} agents", cfg.shrink_below_pct, w.size))
                } else {
                    (clamp(w.size), format!("last wave gained {gain:.2}%: flat {} of {} before shrinking; holding {}", state.flat, cfg.patience, w.size))
                }
            } else {
                state.flat = 0;
                (clamp(w.size), format!("last wave gained {gain:.2}%: holding {} agents", w.size))
            }
        }
    };
    if cfg.budget_agents > 0 {
        let left = cfg.budget_agents.saturating_sub(state.launched());
        if left == 0 {
            return (0, format!("the agent budget of {} is spent", cfg.budget_agents));
        }
        if left < size {
            return (left, format!("{reason}; capped at the {left} agents left in the budget"));
        }
    }
    (size, reason)
}

/// Records a wave once its plans are written.
pub fn record(state: &mut State, first_id: usize, size: usize, recs: &[Rec], optimizer: &str, reason: &str) {
    state.waves.push(Wave { first_id, size, best_before: best_all(recs), optimizer: optimizer.into(), reason: reason.into() });
}

/// Markdown table of the waves: size, the best before and after, and the gain.
pub fn summary(state: &State, recs: &[Rec]) -> String {
    let mut s = String::from("| wave | first id | agents | optimizer | best before | best after | gain | why this size |\n|---|---|---|---|---|---|---|---|\n");
    for (i, w) in state.waves.iter().enumerate() {
        let end = state.waves.get(i + 1).map_or(usize::MAX, |n| n.first_id);
        let after = recs.iter().filter(|r| r.ok && r.id < end).map(|r| r.score).fold(w.best_before, f64::max);
        s += &format!(
            "| {} | {} | {} | {} | {:.4} | {:.4} | {:+.2}% | {} |\n",
            i + 1,
            w.first_id,
            w.size,
            w.optimizer,
            w.best_before,
            after,
            (after / w.best_before - 1.0) * 100.0,
            w.reason
        );
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(id: usize, s: f64) -> Rec {
        Rec { id, ok: true, score: s }
    }

    fn wave(c: &SwarmConfig, st: &mut State, recs: &[Rec], switched: bool) -> usize {
        let (n, _) = next_size(c, st, recs, switched);
        let first = recs.iter().map(|r| r.id).max().unwrap_or(0) + 1;
        record(st, first, n, recs, "x", "");
        n
    }

    #[test]
    fn grows_while_improving_then_shrinks_on_plateau() {
        let c = SwarmConfig::default();
        let mut st = State::default();
        let mut recs = vec![rec(0, 1.0)];
        assert_eq!(wave(&c, &mut st, &recs, false), 3);
        recs.extend([rec(1, 1.2), rec(2, 1.0), rec(3, 0.9)]);
        assert_eq!(wave(&c, &mut st, &recs, false), 6);
        recs.extend((4..10).map(|i| rec(i, if i == 4 { 1.5 } else { 1.0 })));
        assert_eq!(wave(&c, &mut st, &recs, false), 12);
        recs.extend((10..22).map(|i| rec(i, 1.501)));
        assert_eq!(wave(&c, &mut st, &recs, false), 6, "+0.07% is a plateau: halve");
        recs.extend((22..28).map(|i| rec(i, 1.0)));
        assert_eq!(wave(&c, &mut st, &recs, false), 3);
        recs.extend((28..31).map(|i| rec(i, 1.0)));
        assert_eq!(wave(&c, &mut st, &recs, false), 2, "never below min");
    }

    #[test]
    fn holds_in_between_and_respects_patience() {
        let c = SwarmConfig { patience: 2, ..SwarmConfig::default() };
        let mut st = State::default();
        let mut recs = vec![rec(0, 1.0)];
        wave(&c, &mut st, &recs, false);
        recs.extend([rec(1, 1.005), rec(2, 1.0), rec(3, 1.0)]);
        assert_eq!(wave(&c, &mut st, &recs, false), 3, "0.5% is between the thresholds");
        recs.extend([rec(4, 1.0), rec(5, 1.0), rec(6, 1.0)]);
        assert_eq!(wave(&c, &mut st, &recs, false), 3, "first flat wave waits for patience");
        recs.extend([rec(7, 1.0), rec(8, 1.0), rec(9, 1.0)]);
        assert_eq!(wave(&c, &mut st, &recs, false), 2);
    }

    #[test]
    fn switch_holds_or_restarts() {
        let mut c = SwarmConfig::default();
        let mut st = State::default();
        let mut recs = vec![rec(0, 1.0)];
        wave(&c, &mut st, &recs, false);
        recs.extend([rec(1, 2.0), rec(2, 1.0), rec(3, 1.0)]);
        assert_eq!(wave(&c, &mut st, &recs, false), 6);
        recs.extend((4..10).map(|i| rec(i, 1.0)));
        assert_eq!(wave(&c, &mut st, &recs, true), 6, "a switch does not shrink");
        c.restart_on_switch = true;
        recs.extend((10..16).map(|i| rec(i, 1.0)));
        assert_eq!(wave(&c, &mut st, &recs, true), 3);
    }

    #[test]
    fn budget_caps_and_stops() {
        let c = SwarmConfig { budget_agents: 7, ..SwarmConfig::default() };
        let mut st = State::default();
        let mut recs = vec![rec(0, 1.0)];
        assert_eq!(wave(&c, &mut st, &recs, false), 3);
        recs.extend([rec(1, 2.0), rec(2, 1.0), rec(3, 1.0)]);
        assert_eq!(wave(&c, &mut st, &recs, false), 4, "6 capped to the 4 left");
        recs.extend((4..8).map(|i| rec(i, 3.0)));
        assert_eq!(next_size(&c, &mut st, &recs, false).0, 0);
    }

    #[test]
    fn incomplete_wave_holds() {
        let c = SwarmConfig::default();
        let mut st = State::default();
        let mut recs = vec![rec(0, 1.0)];
        wave(&c, &mut st, &recs, false);
        assert_eq!(wave(&c, &mut st, &recs, false), 3, "no results yet: hold, do not shrink");
        recs.extend([rec(7, 2.0), rec(8, 1.0), rec(9, 1.0)]);
        assert_eq!(wave(&c, &mut st, &recs, false), 6);
    }

    #[test]
    fn failed_programs_do_not_count_as_gains() {
        let c = SwarmConfig::default();
        let mut st = State::default();
        let mut recs = vec![rec(0, 1.0)];
        wave(&c, &mut st, &recs, false);
        recs.extend([Rec { id: 1, ok: false, score: 9.0 }, rec(2, 1.0), rec(3, 1.0)]);
        assert_eq!(wave(&c, &mut st, &recs, false), 2);
    }
}
