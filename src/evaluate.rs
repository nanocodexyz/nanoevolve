//! Running the evaluator, the gates around it, and re-measurement of would-be new bests.

use crate::{
    Result,
    config::{AccuracyConfig, Config},
    db::{Db, Eval, Program},
    guard,
    util::{clip, fresh_salt, git, lock_file, mean_sd, relative_sd},
    worktree,
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

/// First slot number of runs outside waves (reeval, calibrate, champion re-measurement), far above
/// any wave slot, so their scratch dirs never collide.
pub const RESERVED_SLOT: usize = 100_000;

/// Runs the evaluator: <evaluator...> <mode> <worktree> <scratch> <out.json>, from the harness copy,
/// with NE_WORK_DIR, NE_PROGRAM_ID, NE_ARTIFACTS, NE_OPPONENTS, NE_BASE and NE_SEED_SALT set. An
/// evaluation killed by a signal (an agent's stray pkill, say) is not a verdict: it runs once more.
pub fn evaluate(cfg: &Config, mode: &str, dir: &Path, slot: usize, out: &Path, id: usize, opponents: &[usize]) -> Eval {
    let first = evaluate_once(cfg, mode, dir, slot, out, id, opponents);
    if first.1 {
        eprintln!("nanoevolve: the evaluation of #{id} was killed by a signal; running it again");
        return evaluate_once(cfg, mode, dir, slot, out, id, opponents).0;
    }
    first.0
}

fn evaluate_once(cfg: &Config, mode: &str, dir: &Path, slot: usize, out: &Path, id: usize, opponents: &[usize]) -> (Eval, bool) {
    use std::os::unix::process::ExitStatusExt;
    let _ = fs::remove_file(out);
    let artifacts = cfg.work_dir.join("programs").join(id.to_string());
    let _ = fs::create_dir_all(&artifacts);
    let scratch = cfg.scratch_dir(slot);
    let _ = fs::create_dir_all(&scratch);
    let argv = worktree::resolve_command(cfg, &cfg.evaluator);
    let run = Command::new(&argv[0])
        .args(&argv[1..])
        .arg(mode)
        .arg(dir)
        .arg(&scratch)
        .arg(out)
        .current_dir(&cfg.harness)
        .envs(cfg.env_for(slot))
        .env("NE_PROGRAM_ID", id.to_string())
        .env("NE_ARTIFACTS", &artifacts)
        .env("NE_OPPONENTS", opponents.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(","))
        .env("NE_BASE", &cfg.base)
        .env("NE_SEED_SALT", if mode == "holdout" { fresh_salt().to_string() } else { "0".into() })
        .output();
    let killed = matches!(&run, Ok(o) if !out.exists() && o.status.signal().is_some());
    let eval = match run {
        Ok(o) if out.exists() => match fs::read_to_string(out).ok().and_then(|s| serde_json::from_str::<Eval>(&s).ok()) {
            Some(e) => e,
            None => Eval::failed("evaluator", format!("evaluator wrote unreadable output; stderr: {}", clip(&String::from_utf8_lossy(&o.stderr), 2000))),
        },
        Ok(o) => Eval::failed("evaluator", format!("evaluator wrote no output ({}); stderr: {}", o.status, clip(&String::from_utf8_lossy(&o.stderr), 2000))),
        Err(e) => Eval::failed("evaluator", format!("evaluator failed to start: {e}")),
    };
    (eval, killed)
}

/// What must not change while agents run: the harness copy (evaluator, task, fixtures) and the
/// configured watch list.
pub fn watched(cfg: &Config) -> Vec<PathBuf> {
    let mut v = vec![cfg.harness.clone()];
    v.extend(cfg.guard.watch.iter().map(|w| cfg.source.join(w)));
    v.sort();
    v.dedup();
    v
}

pub fn snapshot(cfg: &Config) -> guard::Integrity {
    guard::integrity(&watched(cfg))
}

/// Gates a committed candidate must pass before the evaluator runs: the harness is unchanged since
/// the wave was planned, and the diff passes the guard scan.
pub fn pre_gate(cfg: &Config, commit: &str, before: Option<&guard::Integrity>) -> Option<Eval> {
    if let Some(e) = integrity_check(cfg, before, "while agents ran, so no score from this wave can be trusted") {
        return Some(e);
    }
    let mut args = vec!["diff", "-U0", cfg.base.as_str(), commit, "--"];
    args.extend(cfg.editable.iter().map(String::as_str));
    let diff = git(&cfg.repo, &args).unwrap_or_default();
    let problems = guard::scan_diff(&cfg.guard, &diff);
    (!problems.is_empty()).then(|| Eval::failed("guard", format!("Reward-hack guard (nothing was measured):\n- {}", problems.join("\n- "))))
}

/// Integrity checked again after scoring: a watched file changed while this candidate was scored.
pub fn integrity_after(cfg: &Config, before: Option<&guard::Integrity>) -> Option<Eval> {
    integrity_check(cfg, before, "while this candidate was being scored, so its score cannot be trusted")
}

fn integrity_check(cfg: &Config, before: Option<&guard::Integrity>, when: &str) -> Option<Eval> {
    let changed = guard::changed(before?, &snapshot(cfg));
    (!changed.is_empty()).then(|| Eval::failed("integrity", format!("files the evaluator depends on changed {when}: {}", changed.join(", "))))
}

/// Relative measured noise from calibrate, so targets need not have a baseline score of one.
fn noise_sd(cfg: &Config) -> Option<f64> {
    let v: serde_json::Value = serde_json::from_str(&fs::read_to_string(cfg.work_dir.join("noise.json")).ok()?).ok()?;
    relative_sd(v.get("mean")?.as_f64()?, v.get("sd")?.as_f64()?)
}

/// Smallest relative gain over the best that counts as a would-be new best.
pub fn min_gain(cfg: &Config) -> f64 {
    (cfg.accuracy.min_gain_pct / 100.0).max(noise_sd(cfg).map_or(0.0, |sd| 2.0 * sd))
}

/// Combines a candidate's run scores into the score it competes with.
pub fn select_score(acc: &AccuracyConfig, xs: &[f64]) -> f64 {
    let (m, sd) = mean_sd(xs);
    let mut sorted = xs.to_vec();
    sorted.sort_by(f64::total_cmp);
    match acc.select.as_str() {
        "mean" => m,
        "min" => sorted[0],
        "median" => {
            let k = sorted.len();
            if k % 2 == 1 { sorted[k / 2] } else { (sorted[k / 2 - 1] + sorted[k / 2]) / 2.0 }
        }
        _ => m - acc.z * sd / (xs.len() as f64).sqrt(),
    }
}

fn load_runs(cfg: &Config, id: usize) -> Vec<f64> {
    fs::read_to_string(cfg.work_dir.join("runs").join(format!("{id}.json"))).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn save_runs(cfg: &Config, id: usize, runs: &[f64]) {
    let _ = fs::create_dir_all(cfg.work_dir.join("runs"));
    let _ = fs::write(cfg.work_dir.join("runs").join(format!("{id}.json")), serde_json::to_string(runs).unwrap_or_default());
}

fn record_runs(acc: &AccuracyConfig, eval: &mut Eval, first: Option<f64>, fresh: &[f64]) -> f64 {
    let (m, sd) = mean_sd(fresh);
    let chosen = select_score(acc, fresh);
    if let Some(f) = first {
        eval.metrics.insert("score_first".into(), f);
    }
    eval.metrics.insert("score_mean".into(), m);
    eval.metrics.insert("score_sd".into(), sd);
    eval.metrics.insert("score_runs".into(), (fresh.len() + 1) as f64);
    eval.metrics.insert("score_fresh_lcb".into(), m - acc.z * sd / (fresh.len() as f64).sqrt());
    chosen
}

/// Best counting score other than id, read fresh from disk (with ratings applied).
pub fn current_best(cfg: &Config, id: usize) -> f64 {
    Db::open(cfg).map(|db| db.best_except(id)).unwrap_or(f64::NEG_INFINITY)
}

/// Re-measures the champion (the best counting program other than exclude) with more fresh runs, so
/// its score is not the lucky maximum it won with. A champion that fails a re-run is disqualified.
fn remeasure_champion(cfg: &Config, exclude: usize, target_runs: usize) -> Option<(usize, f64)> {
    let acc = &cfg.accuracy;
    let _lock = lock_file(&cfg.work_dir.join("champion.lock")).ok()?;
    let mut db = Db::load(cfg.programs_path(), cfg.islands).ok()?;
    let mut champ = db.ok().filter(|p| p.id != exclude).max_by(|a, b| a.eval.score.total_cmp(&b.eval.score))?.clone();
    if champ.id == 0 || champ.commit.is_empty() {
        return None;
    }
    let mut runs = load_runs(cfg, champ.id);
    if runs.len() >= target_runs.min(4 * acc.confirm_max_runs.max(1)) {
        return Some((champ.id, champ.eval.score));
    }
    let slot = RESERVED_SLOT + 2;
    let dir = cfg.work_dir.join("slots").join("champion");
    worktree::prepare(cfg, &dir, slot, &champ.commit).ok()?;
    let prog_dir = cfg.work_dir.join("programs").join(champ.id.to_string());
    while runs.len() < target_runs {
        let e = evaluate(cfg, &acc.confirm_mode, &dir, slot, &prog_dir.join(format!("champion-{}.json", runs.len())), champ.id, &[]);
        if !e.ok {
            let was = champ.eval.score;
            champ.eval.ok = false;
            champ.eval.stage = format!("confirm:{}", e.stage);
            champ.eval.feedback =
                format!("Was the best at {was:.4}, then failed a re-measurement run at {}:\n{}\n\n{}", e.stage, clip(&e.feedback, 3000), champ.eval.feedback);
            let _ = db.rewrite(cfg, &champ);
            return Some((champ.id, 0.0));
        }
        runs.push(e.score);
    }
    save_runs(cfg, champ.id, &runs);
    let first = champ.eval.metrics.get("score_first").copied().or(Some(champ.eval.score));
    champ.eval.score = record_runs(acc, &mut champ.eval, first, &runs);
    let _ = db.rewrite(cfg, &champ);
    eprintln!("nanoevolve: re-measured champion #{} over {} fresh runs: {:.4}", champ.id, runs.len(), champ.eval.score);
    Some((champ.id, champ.eval.score))
}

/// When a passing candidate would be the new best, evaluates it confirm_runs more times and scores it
/// on those fresh runs only (the first run is why it was picked, so it is biased upward). Close calls
/// race: both the candidate and the champion get more runs. A run that fails a gate fails the
/// candidate. Score targets only: preference targets refit ratings instead.
pub fn confirm(cfg: &Config, best: f64, eval: &mut Eval, dir: &Path, slot: usize, prog_dir: &Path, id: usize) {
    let acc = &cfg.accuracy;
    if !eval.ok || cfg.preferences.is_some() || acc.confirm_runs == 0 {
        return;
    }
    if best.is_finite() && eval.score <= best {
        return;
    }
    let mut runs = vec![eval.score];
    let mut bar = best;
    let max_runs = acc.confirm_max_runs.max(acc.confirm_runs);
    for k in 1..=max_runs {
        let e = evaluate(cfg, &acc.confirm_mode, dir, slot, &prog_dir.join(format!("confirm-{k}.json")), id, &[]);
        if !e.ok {
            let first = eval.score;
            let metrics = std::mem::take(&mut eval.metrics);
            *eval = Eval::failed(
                &format!("confirm:{}", e.stage),
                format!(
                    "Scored {first:.4} on its first evaluation, then failed confirmation run {k} ({} mode) at {}:\n{}",
                    acc.confirm_mode,
                    e.stage,
                    clip(&e.feedback, 4000)
                ),
            );
            eval.metrics = metrics;
            eval.metrics.insert("score_first".into(), first);
            return;
        }
        runs.push(e.score);
        // A deterministic evaluator returns the same score again: more runs would only cost time.
        if k == 1 && (e.score - runs[0]).abs() <= 1e-12 * runs[0].abs().max(1.0) {
            eval.metrics.insert("deterministic".into(), 1.0);
            break;
        }
        if k >= acc.confirm_runs {
            let fresh = &runs[1..];
            let (m, sd) = mean_sd(fresh);
            let se = sd / (fresh.len() as f64).sqrt();
            let lcb = m - acc.z * se;
            let margin = |bar: f64| (2.0 * se).max(if bar.is_finite() { min_gain(cfg) * bar.abs() } else { 0.0 });
            if bar.is_finite()
                && (lcb - bar).abs() <= margin(bar)
                && let Some((_, b)) = remeasure_champion(cfg, id, fresh.len().max(1))
            {
                bar = b;
            }
            if k >= max_runs || !bar.is_finite() || (lcb - bar).abs() > margin(bar) {
                break;
            }
        }
    }
    let fresh = &runs[1..];
    let (m, sd) = mean_sd(fresh);
    let chosen = record_runs(acc, eval, Some(runs[0]), fresh);
    save_runs(cfg, id, fresh);
    eval.feedback += &format!(
        "\n\nConfirmation: first run {:.4}, then {} fresh runs ({} mode): {}; fresh mean {m:.4}, sd {sd:.4}; scored on {} of the fresh runs = {chosen:.4}.",
        runs[0],
        fresh.len(),
        acc.confirm_mode,
        fresh.iter().map(|x| format!("{x:.4}")).collect::<Vec<_>>().join(", "),
        acc.select
    );
    eval.score = chosen;
}

/// A/A test: evaluates the baseline n times and records the score's spread in noise.json, which sets
/// the smallest gain that counts as a new best.
pub fn calibrate(cfg: &Config, n: usize) -> Result<serde_json::Value> {
    let slot = RESERVED_SLOT + 1;
    let dir = cfg.work_dir.join("slots").join("calibrate");
    worktree::prepare(cfg, &dir, slot, &cfg.base)?;
    let mut scores = Vec::new();
    for k in 0..n {
        let e = evaluate(cfg, "eval", &dir, slot, &cfg.work_dir.join(format!("calibrate-{k}.json")), usize::MAX - k, &[]);
        if !e.ok {
            return Err(format!("the baseline failed run {k} of the A/A test at {}: {}", e.stage, clip(&e.feedback, 2000)).into());
        }
        eprintln!("nanoevolve: A/A run {k}: {:.4}", e.score);
        scores.push(e.score);
    }
    let (m, sd) = mean_sd(&scores);
    let relative = relative_sd(m, sd).ok_or("cannot calibrate relative noise around a zero or non-finite score")?;
    let v = serde_json::json!({"runs": scores, "mean": m, "sd": sd, "relative_sd": relative, "min_gain_pct": cfg.accuracy.min_gain_pct.max(200.0 * relative)});
    fs::write(cfg.work_dir.join("noise.json"), serde_json::to_string_pretty(&v)?)?;
    Ok(v)
}

/// Scores a committed candidate: guard and integrity gates, the evaluator, confirmation when it would
/// lead, and the integrity check again. Returns the evaluation and the best it competed with.
pub fn score_candidate(cfg: &Config, p: &Program, dir: &Path, slot: usize, opponents: &[usize], integrity: Option<&guard::Integrity>) -> (Eval, f64) {
    if let Some(failed) = pre_gate(cfg, &p.commit, integrity) {
        return (failed, f64::NEG_INFINITY);
    }
    if cfg.dedupe
        && let Some(dup) = duplicate_of(cfg, p)
    {
        return (Eval::failed("duplicate", format!("the code is identical to program #{dup}, so it was not evaluated again")), f64::NEG_INFINITY);
    }
    let prog_dir = cfg.work_dir.join("programs").join(p.id.to_string());
    for mode in &cfg.cascade {
        let e = evaluate(cfg, mode, dir, slot, &prog_dir.join(format!("cascade-{mode}.json")), p.id, opponents);
        if !e.ok {
            return (Eval::failed(&format!("{mode}:{}", e.stage), e.feedback), f64::NEG_INFINITY);
        }
    }
    let mut e = evaluate(cfg, "eval", dir, slot, &prog_dir.join("eval.json"), p.id, opponents);
    // The bar is read when the evaluation finishes: a concurrent champion re-measurement may have
    // lowered or disqualified the best since the plan was made.
    let bar = current_best(cfg, p.id);
    confirm(cfg, bar, &mut e, dir, slot, &prog_dir, p.id);
    let e = integrity_after(cfg, integrity).unwrap_or(e);
    (e, current_best(cfg, p.id))
}

/// The id of an earlier program whose code (git tree) is identical to this candidate's.
fn duplicate_of(cfg: &Config, p: &Program) -> Option<usize> {
    let db = Db::load(cfg.programs_path(), cfg.islands).ok()?;
    let others: Vec<&Program> = db.programs.iter().filter(|q| q.id != p.id && !q.commit.is_empty()).collect();
    if others.is_empty() {
        return None;
    }
    let mut args: Vec<String> = vec!["rev-parse".into(), format!("{}^{{tree}}", p.commit)];
    args.extend(others.iter().map(|q| format!("{}^{{tree}}", q.commit)));
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = git(&cfg.repo, &refs).ok()?;
    let mut trees = out.lines();
    let mine = trees.next()?;
    others.iter().zip(trees).find(|(_, t)| *t == mine).map(|(q, _)| q.id)
}
