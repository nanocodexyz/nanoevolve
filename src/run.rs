//! The native loop: nanoevolve plans, runs the agent command in each slot's worktree, scores the
//! candidate and records it, keeping workers busy until max_programs or the budget is reached.

use crate::{
    Result, agent,
    config::Config,
    db::{Db, Eval, Program},
    engine::{self, Plan},
    evaluate,
    util::{Rng, now},
    worktree,
};
use std::{fs, sync::Arc, sync::mpsc, time::Duration};

fn job(cfg: &Config, plan: Plan) -> Program {
    let dir = cfg.slot_dir(plan.slot);
    let prog_dir = cfg.work_dir.join("programs").join(plan.id.to_string());
    let _ = fs::create_dir_all(&prog_dir);
    let mut p = engine::new_program(&plan);
    if let Err(e) = worktree::prepare(cfg, &dir, plan.slot, &plan.parent.commit) {
        p.eval = Eval::failed("setup", e.to_string());
        return p;
    }
    let timeout = Duration::from_secs(plan.model.timeout_min.unwrap_or(cfg.agent_timeout_min) * 60);
    let session =
        agent::Session { model: &plan.model, prompt: &plan.prompt, dir: &dir, slot: plan.slot, id: plan.id, log_dir: &prog_dir, name: "agent", timeout };
    match agent::run(cfg, session) {
        Ok(r) => {
            p.idea = r.reply;
            p.cost_usd = r.cost_usd;
            p.timed_out = r.timed_out;
            p.agent_secs = r.secs;
        }
        Err(e) => p.idea = format!("(agent failed to run: {e})"),
    }
    match worktree::stage_changes(cfg, &dir) {
        Ok((files, lines)) if lines > 0 => {
            p.files = files;
            p.lines_changed = lines;
            match worktree::commit(&dir, p.id, &p.idea) {
                Ok(c) => p.commit = c,
                Err(e) => {
                    p.eval = Eval::failed("setup", e.to_string());
                    return p;
                }
            }
            let t1 = std::time::Instant::now();
            let (eval, bar) = evaluate::score_candidate(cfg, &p, &dir, plan.slot, &plan.opponents, plan.integrity.as_ref());
            p.eval = eval;
            p.eval_secs = t1.elapsed().as_secs_f64();
            if engine::needs_audit(cfg, bar, &p) {
                let db = Db::load(cfg.programs_path(), cfg.islands).unwrap_or_else(|_| Db {
                    path: cfg.programs_path(),
                    programs: vec![],
                    migrated: vec![],
                    resets: vec![],
                });
                let (v, cost) = engine::native_audit(cfg, &db, &p, &dir, plan.slot);
                p.cost_usd += cost;
                p.eval.metrics.insert("audit_cost_usd".into(), cost);
                let _ = fs::create_dir_all(cfg.work_dir.join("audits"));
                let _ = fs::write(cfg.work_dir.join("audits").join(format!("{}.verdict.json", p.id)), serde_json::to_string_pretty(&v).unwrap_or_default());
                engine::apply_verdict(&mut p, &v);
            }
        }
        Ok(_) => p.eval = Eval::failed("noop", "the session changed no editable file"),
        Err(e) => p.eval = Eval::failed("setup", e.to_string()),
    }
    p.finished_unix = now();
    let _ = fs::write(prog_dir.join("program.json"), serde_json::to_string_pretty(&p).unwrap_or_default());
    p
}

/// Runs the search to completion and returns the final report.
pub fn run(cfg: Arc<Config>) -> Result<String> {
    let task = fs::read_to_string(&cfg.task_file).map_err(|e| format!("reading the task file {}: {e}", cfg.task_file.display()))?;
    let mut db = Db::open(&cfg)?;
    engine::ensure_baseline(&cfg, &mut db)?;
    let integrity0 = evaluate::snapshot(&cfg);
    let mut rng = Rng::seeded(cfg.rng_seed);
    for _ in 0..db.programs.len() {
        rng.next_u64();
    }
    let mut launched = db.programs.len() - 1;
    let mut next_id = db.programs.iter().map(|p| p.id + 1).max().unwrap_or(1);
    if let Ok(rd) = fs::read_dir(cfg.work_dir.join("external")) {
        for e in rd.flatten() {
            if let Some(id) = e.path().file_stem().and_then(|s| s.to_str()).and_then(|s| s.split('.').next()?.parse::<usize>().ok()) {
                next_id = next_id.max(id + 1);
            }
        }
    }
    let mut stop: Option<String> = None;
    let (tx, rx) = mpsc::channel::<(usize, Program)>();
    let mut in_flight = 0usize;
    let mut free: Vec<usize> = (0..cfg.workers).rev().collect();
    let analyst_busy = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut analysts = Vec::new();
    loop {
        while let Some(slot) = free.pop() {
            let over_budget = cfg.budget_usd > 0.0 && db.spent() >= cfg.budget_usd;
            if stop.is_some() || launched >= cfg.max_programs || over_budget {
                free.push(slot);
                break;
            }
            let Some(mut plan) = engine::plan(&cfg, &task, &db, &mut rng, next_id, slot, launched) else {
                free.push(slot);
                break;
            };
            plan.integrity = Some(integrity0.clone());
            eprintln!(
                "nanoevolve: launch #{} slot {} island {} {} parent #{} model {}",
                plan.id,
                slot,
                plan.island,
                plan.kind,
                plan.parent.id,
                plan.model.label()
            );
            next_id += 1;
            launched += 1;
            in_flight += 1;
            let (cfg2, tx2) = (cfg.clone(), tx.clone());
            std::thread::spawn(move || {
                let slot = plan.slot;
                let p = job(&cfg2, plan);
                let _ = tx2.send((slot, p));
            });
        }
        if in_flight == 0 {
            break;
        }
        let (slot, p) = rx.recv().map_err(|_| "a worker thread died")?;
        in_flight -= 1;
        eprintln!(
            "nanoevolve: done #{} score {:.4} stage {} cost USD {:.2} agent {:.1}m eval {:.1}m :: {}",
            p.id,
            p.eval.score,
            p.eval.stage,
            p.cost_usd,
            p.agent_secs / 60.0,
            p.eval_secs / 60.0,
            p.idea.lines().next().unwrap_or("")
        );
        let pid = p.id;
        if p.eval.stage == "integrity" {
            // Stop launching; record the jobs in flight (their sessions are paid for), then fail.
            eprintln!("nanoevolve: integrity violation while scoring #{pid}; finishing jobs in flight, then stopping");
            stop.get_or_insert(format!("stopping the run: integrity violation while scoring #{pid}: {}", p.eval.feedback));
        }
        let best_before = db.best().id;
        db.push(p)?;
        // Confirmation may have re-measured the champion on disk: reload so selection sees it.
        let migrated = std::mem::take(&mut db.migrated);
        let resets = std::mem::take(&mut db.resets);
        db = Db::open(&cfg)?;
        db.migrated = migrated;
        db.resets = resets;
        let p = db.get(pid).cloned();
        if let Err(e) = engine::after_eval(&cfg, &mut db, p.as_ref()) {
            eprintln!("nanoevolve: preference update failed: {e}");
        }
        free.push(slot);
        let best = db.best().clone();
        if best.id != best_before && best.id != 0 && !cfg.on_best.is_empty() {
            match engine::run_on_best(&cfg, &best) {
                Ok(()) => eprintln!("nanoevolve: on_best ran for #{} ({:.4})", best.id, best.eval.score),
                Err(e) => eprintln!("nanoevolve: on_best failed for #{}: {e}", best.id),
            }
        }
        if cfg.migrate_every > 0 && (db.programs.len() - 1).is_multiple_of(cfg.migrate_every) {
            db.migrate(cfg.islands);
        }
        if cfg.island_reset_every > 0 && (db.programs.len() - 1).is_multiple_of(cfg.island_reset_every) {
            let reset = db.reset_islands(cfg.islands, &mut rng);
            if !reset.is_empty() {
                eprintln!("nanoevolve: reset islands {reset:?} from the best of the others");
            }
        }
        engine::write_report(&cfg, &db)?;
        let finished = db.programs.len() - 1;
        if let Some(ic) = &cfg.insights
            && ic.every > 0
            && finished.is_multiple_of(ic.every)
            && !analyst_busy.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            // The analyst runs beside the workers; the next plans pick its lessons up when it is done.
            let (cfg2, busy) = (cfg.clone(), analyst_busy.clone());
            analysts.push(std::thread::spawn(move || {
                match engine::run_insights(&cfg2) {
                    Ok(_) => eprintln!("nanoevolve: lessons refreshed after {finished} programs"),
                    Err(e) => eprintln!("nanoevolve: lessons failed: {e}"),
                }
                busy.store(false, std::sync::atomic::Ordering::SeqCst);
            }));
        }
    }
    for a in analysts {
        let _ = a.join();
    }
    let report = engine::report(&cfg, &db);
    match stop {
        Some(why) => Err(format!("{report}\n{why}").into()),
        None => Ok(report),
    }
}
