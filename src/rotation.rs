//! Optimizer rotation.
//!
//! A search that plateaus is rarely at the best result its budget can reach: a fresh optimizer of
//! a different kind, seeded with the stuck best, usually keeps going. This module decides, before
//! each wave, which optimizer runs it:
//!
//! - An *epoch* is a run of one optimizer from the best program at the time it started.
//! - The epoch ends on a plateau (its last `plateau_window` evaluations raised the best by less than
//!   `plateau_pct`) or when it has used its slice of the shared budget (`slice_evals`).
//! - An optimizer that ended an epoch without beating the epoch's starting best by the plateau
//!   margin, or that plateaued at the end, is *stuck* at the current best. A new best clears every
//!   other optimizer's stuck mark, since they plateaued from an older best.
//! - The next epoch goes to an optimizer that is not stuck and differs from the one that just ran,
//!   ranked by how many new bests it produced so far, then by configuration order after the last.
//! - The rotation stops when every optimizer is stuck at the same best, or the budget is spent.
//!
//! The state is a small JSON file next to the program database; every decision is derived from it
//! and the ingested programs, so it survives restarts and box moves.

use serde::{Deserialize, Serialize};

/// One optimizer in the rotation: a mutation model, a strategy and how much context it inherits.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
pub struct Optimizer {
    /// Unique name, recorded on every program it produces.
    pub name: String,
    /// Mutation model passed to the agent command as {model}; empty uses the agent's default.
    #[serde(default)]
    pub model: String,
    #[serde(default = "default_thinking")]
    pub thinking: String,
    /// Agent harness passed to the agent command as {harness}; empty uses the agent's default.
    #[serde(default)]
    pub harness: String,
    pub strategy: Strategy,
    /// Whether prompts carry inspirations and the list of every idea tried so far. Fresh
    /// optimizers usually run without it, since the history anchors agents to old ideas.
    #[serde(default = "default_true")]
    pub inherit_history: bool,
}

fn default_thinking() -> String {
    "high".into()
}
fn default_true() -> bool {
    true
}
fn default_pct() -> f64 {
    1.0
}

#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Strategy {
    /// The standard evolutionary step: improve the parent, informed by inspirations.
    Evolve,
    /// Read the best program's evaluator report and profiles, then make targeted edits.
    Reflective,
    /// Rewrite the hot path from first principles.
    Rewrite,
    /// Merge the strongest ideas of the top elites.
    Crossover,
    /// Keep the algorithms; sweep tunable parameters.
    Autotune,
}

impl Strategy {
    /// Instructions appended to the mutation prompt.
    pub fn prompt(self) -> &'static str {
        match self {
            Strategy::Evolve => "",
            Strategy::Reflective => {
                "Strategy: reflective. The search has stalled at this program. Before editing, study the parent's evaluator report above (per-scenario counters, allocations, largest sinks), profile the weakest scenarios with perf on the evaluator's binary, and read where the time goes. Then make targeted edits to the largest measured sinks. In your final message, name the measurement behind each edit."
            }
            Strategy::Rewrite => {
                "Strategy: radical rewrite. Incremental changes have plateaued at this program. Rethink the hot path from first principles: data layout, algorithm, batching, and which work can be skipped entirely while keeping outputs byte-identical. A large rewrite of one component is welcome; small tweaks are not the goal."
            }
            Strategy::Crossover => {
                "Strategy: crossover. Your parent and the inspiration programs below found different wins. Merge the strongest ideas of each into the parent, resolving conflicts, so the result beats every one of them. Measure each merged idea with ./ne quick and drop any that does not pay."
            }
            Strategy::Autotune => {
                "Strategy: parameter sweep. Keep the algorithms as they are. Find every tunable (thresholds, capacities, batch and chunk sizes, cache sizes, parallelism cutoffs, inlining and cold-path hints) and sweep them systematically with ./ne quick, keeping only settings that help the whole scenario mix."
            }
        }
    }
}

#[derive(Deserialize, Clone, Debug)]
pub struct RotationConfig {
    pub optimizers: Vec<Optimizer>,
    /// Minimum relative improvement, in percent, that is not a plateau.
    #[serde(default = "default_pct")]
    pub plateau_pct: f64,
    /// Evaluations the plateau test looks back over; 0 means one wave.
    #[serde(default)]
    pub plateau_window: usize,
    /// Most evaluations one epoch may use before the next optimizer gets a turn.
    pub slice_evals: usize,
    /// Evaluations the whole rotation may use.
    pub budget_evals: usize,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct State {
    pub epochs: Vec<Epoch>,
    /// Optimizers stuck at the current best.
    pub stuck: Vec<String>,
    /// Every new best the rotation produced, and which optimizer produced it.
    pub wins: Vec<Win>,
    pub stopped: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Epoch {
    pub optimizer: String,
    /// Programs with a larger ID that carry this optimizer's name belong to this epoch.
    pub after_id: usize,
    pub start_best: f64,
    pub start_best_id: usize,
    /// Why it ended, once it has.
    pub closed: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Win {
    pub program: usize,
    pub optimizer: String,
    pub score: f64,
    pub previous: f64,
}

/// What the rotation needs to know about an evaluated program.
#[derive(Clone, Debug)]
pub struct Rec {
    pub id: usize,
    pub optimizer: String,
    pub ok: bool,
    pub score: f64,
}

#[derive(Debug, PartialEq)]
pub enum Decision {
    /// Run the next wave with this optimizer; `fresh` means a new epoch seeded from the best.
    Run {
        optimizer: Optimizer,
        fresh: bool,
        reason: String,
    },
    Stop {
        reason: String,
    },
}

fn best_of<'a>(recs: impl Iterator<Item = &'a Rec>) -> Option<(usize, f64)> {
    recs.filter(|r| r.ok).fold(None, |acc, r| match acc {
        Some((_, s)) if s >= r.score => acc,
        _ => Some((r.id, r.score)),
    })
}

fn record_wins(state: &mut State, recs: &[Rec]) {
    let mut sorted: Vec<&Rec> = recs.iter().collect();
    sorted.sort_by_key(|r| r.id);
    let mut best = f64::NEG_INFINITY;
    for r in sorted {
        if !r.ok || r.score <= best {
            continue;
        }
        if best.is_finite() && !r.optimizer.is_empty() && !state.wins.iter().any(|w| w.program == r.id) {
            state.wins.push(Win { program: r.id, optimizer: r.optimizer.clone(), score: r.score, previous: best });
        }
        best = r.score;
    }
}

/// Decides the optimizer for the next wave of `wave_slots` agents and updates `state`.
pub fn step(cfg: &RotationConfig, state: &mut State, recs: &[Rec], wave_slots: usize) -> Decision {
    if let Some(reason) = &state.stopped {
        return Decision::Stop { reason: reason.clone() };
    }
    record_wins(state, recs);
    let (best_id, best) = best_of(recs.iter()).unwrap_or((0, 1.0));
    let max_id = recs.iter().map(|r| r.id).max().unwrap_or(0);
    let in_epoch = |e: &Epoch| -> Vec<&Rec> {
        let mut v: Vec<&Rec> = recs.iter().filter(|r| r.id > e.after_id && r.optimizer == e.optimizer).collect();
        v.sort_by_key(|r| r.id);
        v
    };
    let used: usize = state.epochs.iter().map(|e| in_epoch(e).len()).sum();
    if used >= cfg.budget_evals {
        return stop(state, format!("the shared budget of {} evaluations is spent; best #{best_id} {best:.4}", cfg.budget_evals));
    }
    let min_gain = cfg.plateau_pct / 100.0;
    let mut reason = String::from("first epoch");
    let mut current: Option<String> = None;
    if let Some(e) = state.epochs.last().cloned() {
        let evs = in_epoch(&e);
        let n = evs.len();
        let k = if cfg.plateau_window == 0 { wave_slots.max(1) } else { cfg.plateau_window };
        let epoch_best = best_of(evs.iter().copied()).map_or(e.start_best, |(_, s)| s.max(e.start_best));
        let improved = epoch_best >= e.start_best * (1.0 + min_gain);
        let plateaued = n >= k && {
            let before = best_of(evs[..n - k].iter().copied()).map_or(e.start_best, |(_, s)| s.max(e.start_best));
            let after = best_of(evs[n - k..].iter().copied()).map_or(before, |(_, s)| s.max(before));
            after < before * (1.0 + min_gain)
        };
        let exhausted = n >= cfg.slice_evals;
        if !plateaued && !exhausted {
            let opt = find(cfg, &e.optimizer);
            return Decision::Run {
                optimizer: opt,
                fresh: false,
                reason: format!("{} continues: {n} of {} evaluations used, not plateaued", e.optimizer, cfg.slice_evals),
            };
        }
        reason = if plateaued {
            format!("{} plateaued: its last {k} evaluations gained under {}%", e.optimizer, cfg.plateau_pct)
        } else {
            format!("{} used its slice of {} evaluations", e.optimizer, cfg.slice_evals)
        };
        if let Some(last) = state.epochs.last_mut() {
            last.closed = Some(reason.clone());
        }
        if improved {
            state.stuck.clear();
        }
        if (plateaued || !improved) && !state.stuck.contains(&e.optimizer) {
            state.stuck.push(e.optimizer.clone());
        }
        current = Some(e.optimizer);
    }
    let wins = |name: &str| state.wins.iter().filter(|w| w.optimizer == name).count();
    let n_opt = cfg.optimizers.len().max(1);
    let start = current.as_ref().and_then(|c| cfg.optimizers.iter().position(|o| &o.name == c)).map_or(0, |i| i + 1);
    let mut order: Vec<usize> = (0..cfg.optimizers.len()).map(|j| (start + j) % n_opt).collect();
    // Stable: equal win counts keep rotation order.
    order.sort_by_key(|i| std::cmp::Reverse(wins(&cfg.optimizers[*i].name)));
    let pick = order
        .iter()
        .map(|i| &cfg.optimizers[*i])
        .filter(|o| !state.stuck.contains(&o.name))
        .find(|o| Some(&o.name) != current.as_ref())
        .or_else(|| cfg.optimizers.iter().find(|o| Some(&o.name) == current.as_ref() && !state.stuck.contains(&o.name)))
        .cloned();
    let Some(opt) = pick else {
        return stop(state, format!("every optimizer plateaued from best #{best_id} {best:.4}; last: {reason}"));
    };
    state.epochs.push(Epoch { optimizer: opt.name.clone(), after_id: max_id, start_best: best, start_best_id: best_id, closed: None });
    let reason = format!("{reason}; switching to {} seeded from #{best_id} {best:.4}", opt.name);
    Decision::Run { optimizer: opt, fresh: true, reason }
}

fn find(cfg: &RotationConfig, name: &str) -> Optimizer {
    cfg.optimizers.iter().find(|o| o.name == name).cloned().unwrap_or_else(|| cfg.optimizers[0].clone())
}

fn stop(state: &mut State, reason: String) -> Decision {
    state.stopped = Some(reason.clone());
    if let Some(e) = state.epochs.last_mut() {
        e.closed.get_or_insert_with(|| reason.clone());
    }
    Decision::Stop { reason }
}

/// Markdown summary: epochs, and which optimizer produced each new best.
pub fn summary(state: &State) -> String {
    let mut s = String::from("| epoch | optimizer | seeded from | start best | ended |\n|---|---|---|---|---|\n");
    for (i, e) in state.epochs.iter().enumerate() {
        s += &format!("| {} | {} | #{} | {:.4} | {} |\n", i + 1, e.optimizer, e.start_best_id, e.start_best, e.closed.as_deref().unwrap_or("running"));
    }
    s += "\n| new best | optimizer | score | previous | gain |\n|---|---|---|---|---|\n";
    for w in &state.wins {
        s += &format!("| #{} | {} | {:.4} | {:.4} | {:+.1}% |\n", w.program, w.optimizer, w.score, w.previous, (w.score / w.previous - 1.0) * 100.0);
    }
    if let Some(r) = &state.stopped {
        s += &format!("\nstopped: {r}\n");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opt(name: &str, strategy: Strategy) -> Optimizer {
        Optimizer { name: name.into(), model: "model-a".into(), thinking: "high".into(), harness: String::new(), strategy, inherit_history: true }
    }
    fn cfg() -> RotationConfig {
        RotationConfig {
            optimizers: vec![opt("evolve", Strategy::Evolve), opt("reflect", Strategy::Reflective), opt("rewrite", Strategy::Rewrite)],
            plateau_pct: 1.0,
            plateau_window: 0,
            slice_evals: 9,
            budget_evals: 100,
        }
    }
    fn rec(id: usize, o: &str, s: f64) -> Rec {
        Rec { id, optimizer: o.into(), ok: true, score: s }
    }
    fn name(d: &Decision) -> &str {
        match d {
            Decision::Run { optimizer, .. } => &optimizer.name,
            Decision::Stop { .. } => "STOP",
        }
    }

    #[test]
    fn plateau_switches_to_another_optimizer() {
        let c = cfg();
        let mut st = State::default();
        let mut recs = vec![rec(0, "", 1.0)];
        assert_eq!(name(&step(&c, &mut st, &recs, 3)), "evolve");
        recs.extend([rec(1, "evolve", 1.5), rec(2, "evolve", 1.2), rec(3, "evolve", 1.1)]);
        assert!(matches!(step(&c, &mut st, &recs, 3), Decision::Run { fresh: false, .. }));
        recs.extend([rec(4, "evolve", 1.505), rec(5, "evolve", 1.4), rec(6, "evolve", 0.0)]);
        let d = step(&c, &mut st, &recs, 3);
        assert_eq!(name(&d), "reflect");
        assert!(matches!(d, Decision::Run { fresh: true, .. }));
        assert_eq!(st.stuck, vec!["evolve".to_string()]);
        assert_eq!(st.epochs[1].start_best_id, 4);
    }

    #[test]
    fn new_best_clears_stuck_and_wins_are_logged() {
        let c = cfg();
        let mut st = State::default();
        let mut recs = vec![rec(0, "", 1.0)];
        step(&c, &mut st, &recs, 3);
        recs.extend([rec(1, "evolve", 1.0), rec(2, "evolve", 0.9), rec(3, "evolve", 1.0)]);
        assert_eq!(name(&step(&c, &mut st, &recs, 3)), "reflect");
        assert_eq!(st.stuck, vec!["evolve".to_string()]);
        recs.extend([rec(4, "reflect", 1.3), rec(5, "reflect", 1.2), rec(6, "reflect", 1.0)]);
        assert!(matches!(step(&c, &mut st, &recs, 3), Decision::Run { fresh: false, .. }));
        recs.extend([rec(7, "reflect", 1.3), rec(8, "reflect", 1.0), rec(9, "reflect", 1.0)]);
        // reflect beat the old best, clearing evolve's mark, and then plateaued; reflect has a win
        // but is the one that just ran, so the next distinct optimizer in rotation order runs.
        let d = step(&c, &mut st, &recs, 3);
        assert_eq!(st.stuck, vec!["reflect".to_string()]);
        assert_eq!(name(&d), "rewrite");
        assert_eq!(st.wins.iter().map(|w| (w.program, w.optimizer.as_str())).collect::<Vec<_>>(), vec![(4, "reflect")]);
    }

    #[test]
    fn winners_are_tried_first() {
        let c = cfg();
        let mut st = State::default();
        let mut recs = vec![rec(0, "", 1.0)];
        step(&c, &mut st, &recs, 3); // evolve
        recs.extend([rec(1, "evolve", 0.9), rec(2, "evolve", 0.9), rec(3, "evolve", 0.9)]);
        step(&c, &mut st, &recs, 3); // reflect
        recs.extend([rec(4, "reflect", 0.9), rec(5, "reflect", 0.9), rec(6, "reflect", 0.9)]);
        step(&c, &mut st, &recs, 3); // rewrite
        recs.extend([rec(7, "rewrite", 2.0), rec(8, "rewrite", 0.9), rec(9, "rewrite", 0.9)]);
        assert!(matches!(step(&c, &mut st, &recs, 3), Decision::Run { fresh: false, .. }));
        recs.extend([rec(10, "rewrite", 1.0), rec(11, "rewrite", 1.0), rec(12, "rewrite", 1.0)]);
        // rewrite won and plateaued at 2.0: the others are unstuck and get the new best
        assert_eq!(name(&step(&c, &mut st, &recs, 3)), "evolve");
        assert_eq!(st.stuck, vec!["rewrite".to_string()]);
    }

    #[test]
    fn stops_when_every_optimizer_is_stuck_at_the_same_best() {
        let c = cfg();
        let mut st = State::default();
        let mut recs = vec![rec(0, "", 1.0)];
        let mut id = 0;
        let mut seen = vec![];
        loop {
            let d = step(&c, &mut st, &recs, 3);
            if let Decision::Stop { reason } = &d {
                assert!(reason.contains("every optimizer plateaued"), "{reason}");
                break;
            }
            let n = name(&d).to_string();
            seen.push(n.clone());
            for _ in 0..3 {
                id += 1;
                recs.push(rec(id, &n, 0.99));
            }
            assert!(id < 100);
        }
        assert_eq!(seen, vec!["evolve", "reflect", "rewrite"]);
    }

    #[test]
    fn slice_exhaustion_rotates_without_marking_an_improving_optimizer_stuck() {
        let mut c = cfg();
        c.slice_evals = 3;
        let mut st = State::default();
        let mut recs = vec![rec(0, "", 1.0)];
        step(&c, &mut st, &recs, 1);
        recs.extend([rec(1, "evolve", 1.1), rec(2, "evolve", 1.2), rec(3, "evolve", 1.3)]);
        // a used-up slice always hands over to a different optimizer, but evolve is still improving,
        // so it is not stuck and stays in the rotation
        assert_eq!(name(&step(&c, &mut st, &recs, 1)), "reflect");
        assert!(st.stuck.is_empty());
        recs.extend([rec(4, "reflect", 1.0), rec(5, "reflect", 1.0), rec(6, "reflect", 1.0)]);
        // reflect plateaued at evolve's best; evolve has the wins, so it goes next
        assert_eq!(name(&step(&c, &mut st, &recs, 1)), "evolve");
        assert_eq!(st.stuck, vec!["reflect".to_string()]);
    }

    #[test]
    fn budget_stops_the_rotation() {
        let mut c = cfg();
        c.budget_evals = 3;
        let mut st = State::default();
        let mut recs = vec![rec(0, "", 1.0)];
        step(&c, &mut st, &recs, 3);
        recs.extend([rec(1, "evolve", 1.5), rec(2, "evolve", 1.6), rec(3, "evolve", 1.7)]);
        assert!(matches!(step(&c, &mut st, &recs, 3), Decision::Stop { .. }));
        assert!(matches!(step(&c, &mut st, &recs, 3), Decision::Stop { .. }));
    }
}
