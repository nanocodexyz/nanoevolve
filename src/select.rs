//! Choosing what to mutate and with which model.
//!
//! Parent selection modes (manifest "selection"):
//! - map_elites: the original rule. 20% the best, 50% a random elite of the island's MAP-Elites grid,
//!   30% one of the island's top three.
//! - weighted: every passing program on the island (and the global best) can be a parent, with weight
//!   sigmoid(lambda * z-score) / sqrt(1 + children), as in ShinkaEvolve and the Darwin Godel Machine: good
//!   programs are favored, and programs that were already expanded many times give way to others.
//!
//! Model selection (manifest "model_selection"):
//! - weights: pick by the configured weights.
//! - thompson: a bandit over models. A model's success is a passing child that beat its parent;
//!   each plan samples Beta(1 + successes, 1 + failures) per model, scaled by its weight, and takes the
//!   largest. Models that keep producing improvements get more of the budget.

use crate::{
    config::{Config, ModelChoice},
    db::{Db, Program, counts},
    util::Rng,
};

pub fn model(cfg: &Config, db: &Db, rng: &mut Rng) -> Option<ModelChoice> {
    let open: Vec<&ModelChoice> = cfg.models.iter().filter(|m| m.budget_usd.is_none_or(|b| db.spent_on(&m.label()) < b)).collect();
    if open.is_empty() {
        return None;
    }
    if cfg.model_selection == "thompson" {
        let mut best: Option<(f64, &ModelChoice)> = None;
        for m in &open {
            let (s, f) = record(db, &m.label());
            let draw = beta(rng, 1 + s, 1 + f) * m.weight.max(1e-9);
            if best.is_none_or(|(b, _)| draw > b) {
                best = Some((draw, m));
            }
        }
        return best.map(|(_, m)| m.clone());
    }
    let total_w: f64 = open.iter().map(|m| m.weight).sum();
    let mut pick = rng.unit() * total_w;
    for m in &open {
        if pick < m.weight {
            return Some((*m).clone());
        }
        pick -= m.weight;
    }
    Some(open[0].clone())
}

/// A model's (successes, failures): children that passed and beat their parent, and the rest.
pub fn record(db: &Db, label: &str) -> (usize, usize) {
    let (mut s, mut f) = (0, 0);
    for p in db.programs.iter().filter(|p| p.model == label) {
        let parent = p.parent.and_then(|x| db.get(x)).map(|q| q.eval.score).unwrap_or(f64::NEG_INFINITY);
        if counts(p) && p.eval.score > parent {
            s += 1;
        } else {
            f += 1;
        }
    }
    (s, f)
}

/// A Beta(a, b) draw for integer shapes, from Gamma draws as sums of exponentials.
fn beta(rng: &mut Rng, a: usize, b: usize) -> f64 {
    let gamma = |rng: &mut Rng, k: usize| -> f64 { (0..k).map(|_| -(1.0 - rng.unit()).max(1e-300).ln()).sum() };
    let x = gamma(rng, a);
    let y = gamma(rng, b);
    x / (x + y)
}

pub fn parent(cfg: &Config, db: &Db, rng: &mut Rng, island: usize) -> Program {
    let pool = db.island_pool(island);
    if cfg.selection == "weighted" {
        return weighted(db, rng, pool, cfg.selection_lambda);
    }
    let elites = db.elites(cfg, island);
    let r = rng.unit();
    if pool.is_empty() {
        if r < 0.5 { db.best().clone() } else { db.programs[0].clone() }
    } else if r < 0.2 || elites.is_empty() {
        db.best().clone()
    } else if r < 0.7 {
        elites[rng.below(elites.len())].clone()
    } else {
        let mut v = pool.clone();
        v.sort_by(|a, b| b.eval.score.total_cmp(&a.eval.score));
        v[rng.below(v.len().min(3))].clone()
    }
}

fn weighted<'a>(db: &'a Db, rng: &mut Rng, mut pool: Vec<&'a Program>, lambda: f64) -> Program {
    let best = db.best();
    if !pool.iter().any(|p| p.id == best.id) {
        pool.push(best);
    }
    if pool.len() == 1 {
        return pool[0].clone();
    }
    let scores: Vec<f64> = pool.iter().map(|p| p.eval.score).collect();
    let mut sorted = scores.clone();
    sorted.sort_by(f64::total_cmp);
    let median = sorted[sorted.len() / 2];
    let mean = scores.iter().sum::<f64>() / scores.len() as f64;
    let sd = (scores.iter().map(|s| (s - mean).powi(2)).sum::<f64>() / scores.len() as f64).sqrt();
    let scale = if sd > 0.0 && sd.is_finite() { sd } else { 1.0 };
    let weights: Vec<f64> = pool
        .iter()
        .map(|p| {
            let z = (p.eval.score - median) / scale;
            let children = db.programs.iter().filter(|q| q.parent == Some(p.id)).count();
            1.0 / (1.0 + (-lambda * z).exp()) / (1.0 + children as f64).sqrt()
        })
        .collect();
    let total: f64 = weights.iter().sum();
    let mut pick = rng.unit() * total;
    for (p, w) in pool.iter().zip(&weights) {
        if pick < *w {
            return (*p).clone();
        }
        pick -= w;
    }
    pool[pool.len() - 1].clone()
}

#[cfg(test)]
mod tests {
    use super::beta;
    use crate::util::Rng;

    #[test]
    fn beta_draws_center_on_the_mean() {
        let mut rng = Rng::seeded(3);
        let n = 4000;
        let m: f64 = (0..n).map(|_| beta(&mut rng, 9, 3)).sum::<f64>() / n as f64;
        assert!((m - 0.75).abs() < 0.02, "{m}");
    }
}
