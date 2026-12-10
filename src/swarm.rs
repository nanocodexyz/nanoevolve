//! Adaptive swarm size scheduler.

use crate::json::{FromJson, ObjReader, ToJson, Value};

#[derive(Clone, Debug)]
pub struct SwarmConfig {
    pub initial: usize,
    pub min: usize,
    pub max: usize,
    pub grow: f64,
    pub shrink: f64,
    pub grow_above_pct: f64,
    pub shrink_below_pct: f64,
    pub patience: usize,
    pub restart_on_switch: bool,
    pub budget_agents: usize,
}

impl Default for SwarmConfig {
    fn default() -> Self {
        SwarmConfig {
            initial: 3,
            min: 2,
            max: 12,
            grow: 2.0,
            shrink: 0.5,
            grow_above_pct: 1.0,
            shrink_below_pct: 0.25,
            patience: 1,
            restart_on_switch: false,
            budget_agents: 0,
        }
    }
}

impl FromJson for SwarmConfig {
    fn from_json(v: &Value) -> crate::Result<Self> {
        let mut r = ObjReader::new(v, "swarm")?;
        let cfg = SwarmConfig {
            initial: r.opt_or("initial", 3)?,
            min: r.opt_or("min", 2)?,
            max: r.opt_or("max", 12)?,
            grow: r.opt_or("grow", 2.0)?,
            shrink: r.opt_or("shrink", 0.5)?,
            grow_above_pct: r.opt_or("grow_above_pct", 1.0)?,
            shrink_below_pct: r.opt_or("shrink_below_pct", 0.25)?,
            patience: r.opt_or("patience", 1)?,
            restart_on_switch: r.opt_or("restart_on_switch", false)?,
            budget_agents: r.opt_or("budget_agents", 0)?,
        };
        Ok(cfg)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Wave {
    pub first_id: usize,
    pub size: usize,
    pub best_before: f64,
    pub optimizer: String,
    pub reason: String,
}

impl ToJson for Wave {
    fn to_json(&self) -> Value {
        crate::json::ObjBuilder::new()
            .field("first_id", &self.first_id)
            .field("size", &self.size)
            .field("best_before", &self.best_before)
            .field("optimizer", &self.optimizer)
            .field("reason", &self.reason)
            .build()
    }
}

impl FromJson for Wave {
    fn from_json(v: &Value) -> crate::Result<Self> {
        let mut r = ObjReader::new(v, "wave")?;
        let w = Wave {
            first_id: r.req("first_id")?,
            size: r.req("size")?,
            best_before: r.req("best_before")?,
            optimizer: r.opt_or("optimizer", String::new())?,
            reason: r.req("reason")?,
        };
        Ok(w)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    pub waves: Vec<Wave>,
    pub flat: usize,
}

impl ToJson for State {
    fn to_json(&self) -> Value {
        crate::json::ObjBuilder::new().field("waves", &self.waves).field("flat", &self.flat).build()
    }
}

impl FromJson for State {
    fn from_json(v: &Value) -> crate::Result<Self> {
        let mut r = ObjReader::new(v, "swarm_state")?;
        let state = State { waves: r.opt_or("waves", Vec::new())?, flat: r.opt_or("flat", 0)? };
        Ok(state)
    }
}

impl State {
    /// Returns the size of the last wave, or the initial size if no waves have run yet.
    pub fn last_size(&self, cfg: &SwarmConfig) -> usize {
        self.waves.last().map(|w| w.size).unwrap_or(cfg.initial)
    }
}

#[derive(Clone, Debug)]
pub struct Rec {
    pub id: usize,
    pub ok: bool,
    pub score: f64,
}

fn best_upto(recs: &[Rec], below: usize) -> f64 {
    recs.iter().filter(|r| r.ok && r.id < below).map(|r| r.score).fold(f64::NEG_INFINITY, f64::max)
}

fn best_from(recs: &[Rec], from: usize) -> f64 {
    recs.iter().filter(|r| r.ok && r.id >= from).map(|r| r.score).fold(f64::NEG_INFINITY, f64::max)
}

/// Decides the next wave size, given the swarm schedule state and the evaluations so far.
/// Returns (size, reason). size 0 means stop.
pub fn next_size(cfg: &SwarmConfig, state: &mut State, recs: &[Rec], switched: bool) -> (usize, String) {
    let total: usize = state.waves.iter().map(|w| w.size).sum();
    if cfg.budget_agents > 0 && total >= cfg.budget_agents {
        return (0, format!("budget_agents {} spent", cfg.budget_agents));
    }
    let current = state.waves.last().map(|w| w.size).unwrap_or(cfg.initial);
    if state.waves.is_empty() {
        return (cfg.initial, "initial wave".into());
    }
    let Some(last) = state.waves.last() else {
        // unreachable: is_empty check above guarantees at least one wave
        return (cfg.min, "unexpected empty waves".into());
    };
    let before = last.best_before;
    let after = best_from(recs, last.first_id);
    let gain_pct = if before.is_finite() && before > 0.0 {
        100.0 * (after - before) / before.abs()
    } else if !before.is_finite() && after.is_finite() {
        100.0
    } else {
        0.0
    };
    if switched && cfg.restart_on_switch {
        state.flat = 0;
        return (cfg.initial, "optimizer switched, restarting".into());
    }
    if switched {
        state.flat = 0;
        return (current, "optimizer switched, holding size".into());
    }
    if gain_pct >= cfg.grow_above_pct {
        state.flat = 0;
        let next = ((current as f64 * cfg.grow).round() as usize).clamp(cfg.min, cfg.max);
        return (next, format!("grew: last wave gained {gain_pct:.2}%"));
    }
    if gain_pct < cfg.shrink_below_pct {
        state.flat += 1;
        if state.flat >= cfg.patience {
            state.flat = 0;
            let next = ((current as f64 * cfg.shrink).round() as usize).clamp(cfg.min, cfg.max);
            return (next, format!("shrunk after {}: last wave gained {gain_pct:.2}%", cfg.patience));
        }
    } else {
        state.flat = 0;
    }
    (current, format!("held: last wave gained {gain_pct:.2}%"))
}

pub fn record(state: &mut State, first_id: usize, size: usize, recs: &[Rec], optimizer: &str, reason: &str) {
    let best_before = best_upto(recs, first_id);
    state.waves.push(Wave {
        first_id,
        size,
        best_before: if best_before.is_finite() { best_before } else { 0.0 },
        optimizer: optimizer.to_owned(),
        reason: reason.to_owned(),
    });
}

pub fn summary(state: &State, recs: &[Rec]) -> String {
    let mut s = String::new();
    for (i, w) in state.waves.iter().enumerate() {
        let next_first = state.waves.get(i + 1).map(|n| n.first_id).unwrap_or(usize::MAX);
        let best = best_from(recs, w.first_id).min(best_upto(recs, next_first));
        let gain = if w.best_before > 0.0 { format!(" (+{:.2}%)", 100.0 * (best - w.best_before) / w.best_before.abs()) } else { String::new() };
        s += &format!("- wave {}: size {} best {:.4}{gain} ({})", i + 1, w.size, best, w.reason);
        s += "\n";
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_default() -> SwarmConfig {
        SwarmConfig::default()
    }

    #[test]
    fn initial_wave_uses_initial_size() {
        let cfg = cfg_default();
        let mut state = State::default();
        let (size, _) = next_size(&cfg, &mut state, &[], false);
        assert_eq!(size, cfg.initial);
    }

    #[test]
    fn json_roundtrip() {
        let s = State { waves: vec![Wave { first_id: 1, size: 3, best_before: 0.5, optimizer: "a".into(), reason: "initial".into() }], flat: 1 };
        let j = crate::json::to_json_string_pretty(&s);
        let s2: State = crate::json::from_str(&j).unwrap();
        assert_eq!(s, s2);
    }
}
