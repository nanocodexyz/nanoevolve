//! Optimizer rotation.

use crate::json::{FromJson, ObjReader, ToJson, Value};

#[derive(Clone, Debug, PartialEq)]
pub struct Optimizer {
    pub name: String,
    pub model: String,
    pub thinking: String,
    pub harness: String,
    pub strategy: Strategy,
    pub inherit_history: bool,
}

impl ToJson for Optimizer {
    fn to_json(&self) -> Value {
        crate::json::ObjBuilder::new()
            .field("name", &self.name)
            .field("model", &self.model)
            .field("thinking", &self.thinking)
            .field("harness", &self.harness)
            .field("strategy", &self.strategy)
            .field("inherit_history", &self.inherit_history)
            .build()
    }
}

impl FromJson for Optimizer {
    fn from_json(v: &Value) -> crate::Result<Self> {
        let mut r = ObjReader::new(v, "optimizer")?;
        let opt = Optimizer {
            name: r.req("name")?,
            model: r.opt_or("model", String::new())?,
            thinking: r.opt_or("thinking", "high".into())?,
            harness: r.opt_or("harness", String::new())?,
            strategy: r.req("strategy")?,
            inherit_history: r.opt_or("inherit_history", true)?,
        };
        Ok(opt)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strategy {
    Evolve,
    Reflective,
    Rewrite,
    Crossover,
    Autotune,
}

impl ToJson for Strategy {
    fn to_json(&self) -> Value {
        Value::String(match self {
            Strategy::Evolve => "evolve",
            Strategy::Reflective => "reflective",
            Strategy::Rewrite => "rewrite",
            Strategy::Crossover => "crossover",
            Strategy::Autotune => "autotune",
        }.to_owned())
    }
}

impl FromJson for Strategy {
    fn from_json(v: &Value) -> crate::Result<Self> {
        match v.as_str().ok_or_else(|| format!("expected strategy string, got {v}"))? {
            "evolve" => Ok(Strategy::Evolve),
            "reflective" => Ok(Strategy::Reflective),
            "rewrite" => Ok(Strategy::Rewrite),
            "crossover" => Ok(Strategy::Crossover),
            "autotune" => Ok(Strategy::Autotune),
            s => Err(format!("unknown strategy {s:?}").into()),
        }
    }
}

impl Strategy {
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

    pub fn as_str(self) -> &'static str {
        match self {
            Strategy::Evolve => "evolve",
            Strategy::Reflective => "reflective",
            Strategy::Rewrite => "rewrite",
            Strategy::Crossover => "crossover",
            Strategy::Autotune => "autotune",
        }
    }
}

#[derive(Clone, Debug)]
pub struct RotationConfig {
    pub optimizers: Vec<Optimizer>,
    pub plateau_pct: f64,
    pub plateau_window: usize,
    pub slice_evals: usize,
    pub budget_evals: usize,
}

impl FromJson for RotationConfig {
    fn from_json(v: &Value) -> crate::Result<Self> {
        let mut r = ObjReader::new(v, "rotation")?;
        let cfg = RotationConfig {
            optimizers: r.req("optimizers")?,
            plateau_pct: r.opt_or("plateau_pct", 1.0)?,
            plateau_window: r.opt_or("plateau_window", 0)?,
            slice_evals: r.req("slice_evals")?,
            budget_evals: r.req("budget_evals")?,
        };
        Ok(cfg)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    pub epochs: Vec<Epoch>,
    pub stuck: Vec<String>,
    pub wins: Vec<Win>,
    pub stopped: Option<String>,
}

impl ToJson for State {
    fn to_json(&self) -> Value {
        crate::json::ObjBuilder::new()
            .field("epochs", &self.epochs)
            .field("stuck", &self.stuck)
            .field("wins", &self.wins)
            .field("stopped", &self.stopped)
            .build()
    }
}

impl FromJson for State {
    fn from_json(v: &Value) -> crate::Result<Self> {
        let mut r = ObjReader::new(v, "rotation_state")?;
        let state = State {
            epochs: r.opt_or("epochs", Vec::new())?,
            stuck: r.opt_or("stuck", Vec::new())?,
            wins: r.opt_or("wins", Vec::new())?,
            stopped: r.opt("stopped")?,
        };
        Ok(state)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Epoch {
    pub optimizer: String,
    pub after_id: usize,
    pub start_best: f64,
    pub start_best_id: usize,
    pub closed: Option<String>,
}

impl ToJson for Epoch {
    fn to_json(&self) -> Value {
        crate::json::ObjBuilder::new()
            .field("optimizer", &self.optimizer)
            .field("after_id", &self.after_id)
            .field("start_best", &self.start_best)
            .field("start_best_id", &self.start_best_id)
            .field("closed", &self.closed)
            .build()
    }
}

impl FromJson for Epoch {
    fn from_json(v: &Value) -> crate::Result<Self> {
        let mut r = ObjReader::new(v, "epoch")?;
        let e = Epoch {
            optimizer: r.req("optimizer")?,
            after_id: r.req("after_id")?,
            start_best: r.req("start_best")?,
            start_best_id: r.req("start_best_id")?,
            closed: r.opt("closed")?,
        };
        Ok(e)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Win {
    pub program: usize,
    pub optimizer: String,
    pub score: f64,
    pub previous: f64,
}

impl ToJson for Win {
    fn to_json(&self) -> Value {
        crate::json::ObjBuilder::new()
            .field("program", &self.program)
            .field("optimizer", &self.optimizer)
            .field("score", &self.score)
            .field("previous", &self.previous)
            .build()
    }
}

impl FromJson for Win {
    fn from_json(v: &Value) -> crate::Result<Self> {
        let mut r = ObjReader::new(v, "win")?;
        let w = Win {
            program: r.req("program")?,
            optimizer: r.req("optimizer")?,
            score: r.req("score")?,
            previous: r.req("previous")?,
        };
        Ok(w)
    }
}

#[derive(Clone, Debug)]
pub struct Rec {
    pub id: usize,
    pub optimizer: String,
    pub ok: bool,
    pub score: f64,
}

#[derive(Debug, PartialEq)]
pub enum Decision {
    Run { optimizer: Optimizer, fresh: bool, reason: String },
    Stop { reason: String },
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

pub fn step(cfg: &RotationConfig, state: &mut State, recs: &[Rec], wave_slots: usize) -> Decision {
    if let Some(reason) = &state.stopped {
        return Decision::Stop { reason: reason.clone() };
    }
    record_wins(state, recs);
    let (_best_id, _best) = best_of(recs.iter()).unwrap_or((0, 1.0));
    let max_id = recs.iter().map(|r| r.id).max().unwrap_or(0);
    let in_epoch = |e: &Epoch| -> Vec<&Rec> {
        let mut v: Vec<&Rec> = recs.iter().filter(|r| r.id > e.after_id && r.optimizer == e.optimizer).collect();
        v.sort_by_key(|r| r.id);
        v
    };
    let used: usize = state.epochs.iter().map(|e| in_epoch(e).len()).sum();
    if used >= cfg.budget_evals {
        let reason = format!("budget_evals {} spent", cfg.budget_evals);
        state.stopped = Some(reason.clone());
        return Decision::Stop { reason };
    }
    let current = state.epochs.last();
    if let Some(e) = current {
        let epoch_recs = in_epoch(e);
        let epoch_best = best_of(epoch_recs.iter().copied()).map_or(e.start_best, |b| b.1);
        let gain_pct = if e.start_best.is_finite() && e.start_best > 0.0 {
            100.0 * (epoch_best - e.start_best) / e.start_best.abs()
        } else {
            0.0
        };
        let window = if cfg.plateau_window > 0 { cfg.plateau_window } else { wave_slots.max(1) };
        let recent = epoch_recs.iter().rev().take(window).copied().collect::<Vec<_>>();
        let recent_best = best_of(recent.iter().copied()).map(|b| b.1);
        let plateau = recent_best.map_or(false, |rb| {
            let gain = if e.start_best.is_finite() && e.start_best > 0.0 {
                100.0 * (rb - e.start_best) / e.start_best.abs()
            } else {
                0.0
            };
            gain < cfg.plateau_pct && epoch_recs.len() >= window
        });
        let slice_done = epoch_recs.len() >= cfg.slice_evals;
        // Clone what we need from the epoch before releasing the immutable borrow.
        let e_start_best = e.start_best;
        let e_optimizer = e.optimizer.clone();
        drop(epoch_recs);
        // e and current are references; NLL releases the borrow here.
        if slice_done || plateau {
            let closed_reason = if plateau {
                format!("plateau: last {window} evals gained only {gain_pct:.2}% (< {}%)", cfg.plateau_pct)
            } else {
                format!("slice done: used {} evals", cfg.slice_evals)
            };
            if let Some(last) = state.epochs.last_mut() {
                last.closed = Some(closed_reason.clone());
            }
            if epoch_best <= e_start_best * (1.0 + cfg.plateau_pct / 100.0) {
                if !state.stuck.contains(&e_optimizer) {
                    state.stuck.push(e_optimizer.clone());
                }
            } else {
                state.stuck.clear();
            }
        } else {
            // Epoch still running.
            let opt = cfg.optimizers.iter().find(|o| o.name == e_optimizer).cloned();
            return opt.map_or(Decision::Stop { reason: "current optimizer not found".into() }, |o| Decision::Run { optimizer: o, fresh: false, reason: "epoch in progress".into() });
        }
    }
    if state.stuck.len() >= cfg.optimizers.len() {
        let reason = "all optimizers stuck at current best".into();
        state.stopped = Some(reason);
        return Decision::Stop { reason: state.stopped.clone().unwrap() };
    }
    let last_opt = state.epochs.last().map(|e| e.optimizer.clone()).unwrap_or_default();
    let wins_of = |name: &str| state.wins.iter().filter(|w| w.optimizer == name).count();
    let next = cfg.optimizers.iter()
        .filter(|o| !state.stuck.contains(&o.name) && o.name != last_opt)
        .max_by_key(|o| wins_of(&o.name));
    let next = next.or_else(|| cfg.optimizers.iter().filter(|o| !state.stuck.contains(&o.name)).next());
    let Some(opt) = next.cloned() else {
        let reason = "no available optimizer".into();
        state.stopped = Some(reason);
        return Decision::Stop { reason: state.stopped.clone().unwrap() };
    };
    let (fresh_id, fresh_best) = best_of(recs.iter()).unwrap_or((0, f64::NEG_INFINITY));
    let reason = format!("starting new epoch for {}", opt.name);
    state.epochs.push(Epoch {
        optimizer: opt.name.clone(),
        after_id: max_id,
        start_best: if fresh_best.is_finite() { fresh_best } else { 1.0 },
        start_best_id: fresh_id,
        closed: None,
    });
    Decision::Run { optimizer: opt, fresh: true, reason }
}

pub fn summary(state: &State) -> String {
    let mut s = String::new();
    if let Some(r) = &state.stopped {
        s += &format!("stopped: {r}\n");
    }
    for e in &state.epochs {
        s += &format!(
            "- epoch {}: best {:.4} from #{} {}\n",
            e.optimizer,
            e.start_best,
            e.start_best_id,
            e.closed.as_deref().map_or("(running)", |c| c)
        );
    }
    if !state.stuck.is_empty() {
        s += &format!("stuck: {}\n", state.stuck.join(", "));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg2() -> RotationConfig {
        RotationConfig {
            optimizers: vec![
                Optimizer { name: "a".into(), model: String::new(), thinking: "high".into(), harness: String::new(), strategy: Strategy::Evolve, inherit_history: true },
                Optimizer { name: "b".into(), model: String::new(), thinking: "high".into(), harness: String::new(), strategy: Strategy::Rewrite, inherit_history: false },
            ],
            plateau_pct: 1.0,
            plateau_window: 2,
            slice_evals: 4,
            budget_evals: 20,
        }
    }

    fn rec(id: usize, optimizer: &str, ok: bool, score: f64) -> Rec {
        Rec { id, optimizer: optimizer.into(), ok, score }
    }

    #[test]
    fn rotation_starts_first_epoch() {
        let cfg = cfg2();
        let mut state = State::default();
        let d = step(&cfg, &mut state, &[], 2);
        assert!(matches!(d, Decision::Run { fresh: true, .. }));
        assert_eq!(state.epochs.len(), 1);
    }

    #[test]
    fn json_roundtrip() {
        let s = State {
            epochs: vec![Epoch { optimizer: "a".into(), after_id: 5, start_best: 1.0, start_best_id: 3, closed: Some("done".into()) }],
            stuck: vec!["b".into()],
            wins: vec![Win { program: 2, optimizer: "a".into(), score: 1.1, previous: 1.0 }],
            stopped: None,
        };
        let j = crate::json::to_json_string_pretty(&s);
        let s2: State = crate::json::from_str(&j).unwrap();
        assert_eq!(s, s2);
    }
}
