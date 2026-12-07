use nanoevolve::{
    Result,
    config::{self, Config, ModelChoice},
    db::{Db, counts},
    engine, evaluate, guard, init, prefs, run,
    util::clip,
};
use std::{fs, path::Path, sync::Arc};

const USAGE: &str = "nanoevolve: evolutionary search over code, one coding-agent session per mutation

usage:
  nanoevolve init <dir> [editable...]          scaffold a target: nanoevolve.json, task.md, evaluate.sh
  nanoevolve <target> [run]                    run the search (resumes from the work dir)
  nanoevolve <target> baseline                 evaluate the baseline once
  nanoevolve <target> report                   programs, metrics, spend, rotation, swarm and guards
  nanoevolve <target> branch <id> <name>       create a branch in the repository at a program's commit
  nanoevolve <target> calibrate [n]            A/A test of the evaluator -> work_dir/noise.json
  nanoevolve <target> reeval <id>              evaluate a recorded program again
  nanoevolve <target> refresh-harness          copy the target directory into the work dir again
  nanoevolve <target> insights                 run the analyst now: lessons from every program -> insights.md
  nanoevolve <target> insights-plan            write the analyst's prompt (an orchestrator writes insights.md)
  nanoevolve <target> where                    print the work dir

external sessions, for orchestrators that run agents themselves:
  nanoevolve <target> plan <slot> [model] [harness] [thinking]
  nanoevolve <target> wave                     plan a wave sized by the swarm schedule (and rotation)
  nanoevolve <target> rotate <slot,slot,...>   plan a wave of the optimizer rotation
  nanoevolve <target> ingest <id> <reply-file> [secs]
  nanoevolve <target> audit-plan <id>          write the reviewer's prompt
  nanoevolve <target> audit <id> <verdict-file> [model]

preference targets:
  nanoevolve <target> refit | surveys

<target> is a nanoevolve.json or the directory holding one.";

fn main() {
    if let Err(e) = cli() {
        eprintln!("nanoevolve: {e}");
        std::process::exit(1);
    }
}

fn arg<T: std::str::FromStr>(argv: &[String], i: usize, what: &str) -> Result<T> {
    argv.get(i).ok_or_else(|| format!("missing {what}\n\n{USAGE}"))?.parse::<T>().map_err(|_| format!("bad {what}: {:?}", argv[i]).into())
}

fn cli() -> Result<()> {
    let argv: Vec<String> = std::env::args().collect();
    let Some(first) = argv.get(1) else {
        println!("{USAGE}");
        return Ok(());
    };
    match first.as_str() {
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            return Ok(());
        }
        "-V" | "--version" => {
            println!("nanoevolve {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        "init" => {
            let dir: String = arg(&argv, 2, "directory")?;
            init::init(Path::new(&dir), &argv[3..])?;
            eprintln!(
                "nanoevolve: wrote {dir}/nanoevolve.json, task.md and evaluate.sh; fill in the task and the evaluator, then run nanoevolve {dir} baseline"
            );
            return Ok(());
        }
        "dst" => {
            let seeds: usize = argv.get(2).and_then(|s| s.parse().ok()).unwrap_or(25);
            let ticks: usize = argv.get(3).and_then(|s| s.parse().ok()).unwrap_or(500);
            let digest = nanoevolve::dst::run(seeds, ticks);
            println!("{}", nanoevolve::dst::format_digest(digest));
            return Ok(());
        }
        _ => {}
    }
    let cfg = Arc::new(Config::load(Path::new(first))?);
    let cmd = argv.get(2).map(String::as_str).unwrap_or("run");
    let task = || fs::read_to_string(&cfg.task_file).map_err(|e| format!("reading the task file {}: {e}", cfg.task_file.display()));
    match cmd {
        "run" => print!("{}", run::run(cfg.clone())?),
        "where" => println!("{}", cfg.work_dir.display()),
        "baseline" => {
            let mut db = Db::open(&cfg)?;
            engine::ensure_baseline(&cfg, &mut db)?;
            let b = &db.programs[0];
            println!("{}", nanoevolve::json!({"ok": b.eval.ok, "stage": b.eval.stage, "score": b.eval.score, "commit": cfg.base}));
        }
        "report" => print!("{}", engine::report(&cfg, &Db::open(&cfg)?)),
        "branch" => {
            let id: usize = arg(&argv, 3, "program id")?;
            let name: String = arg(&argv, 4, "branch name")?;
            let commit = engine::branch(&cfg, id, &name)?;
            println!("{}", nanoevolve::json!({"branch": name, "commit": commit}));
        }
        "calibrate" => {
            let n: usize = argv.get(3).and_then(|s| s.parse().ok()).unwrap_or(5);
            println!("{}", evaluate::calibrate(&cfg, n.max(2))?);
        }
        "reeval" => {
            let p = engine::reeval(&cfg, arg(&argv, 3, "program id")?)?;
            println!("{}", nanoevolve::json!({"id": p.id, "ok": p.eval.ok, "stage": p.eval.stage, "score": p.eval.score, "metrics": p.eval.metrics}));
        }
        "refresh-harness" => {
            config::copy_harness(&cfg.source, &cfg.harness)?;
            eprintln!(
                "nanoevolve: copied {} to {}; scores recorded with the old evaluator may not compare with new ones (reeval them)",
                cfg.source.display(),
                cfg.harness.display()
            );
        }
        "plan" => {
            let slot: usize = arg(&argv, 3, "slot")?;
            let model = match argv.get(4) {
                Some(m) => ModelChoice::new(m, argv.get(5).map(String::as_str).unwrap_or(""), argv.get(6).map(String::as_str).unwrap_or("high")),
                None => cfg.models[slot % cfg.models.len()].clone(),
            };
            println!("{}", nanoevolve::json::to_json_string(&engine::external_plan(&cfg, &task()?, slot, model)?));
        }
        "wave" | "rotate" => {
            let (head, plans) = if cmd == "wave" {
                engine::wave_plan(&cfg, &task()?)?
            } else {
                let slots: Vec<usize> = arg::<String>(&argv, 3, "slots")?.split(',').map(str::parse).collect::<std::result::Result<_, _>>()?;
                engine::rotation_plan(&cfg, &task()?, &slots)?
            };
            println!("{head}");
            for e in plans {
                println!("{}", nanoevolve::json::to_json_string(&e));
            }
        }
        "ingest" => {
            let id: usize = arg(&argv, 3, "program id")?;
            let reply: String = arg(&argv, 4, "reply file")?;
            let secs = argv.get(5).and_then(|s| s.parse().ok()).unwrap_or(0.0);
            let (p, audit) = engine::external_ingest(&cfg, id, Path::new(&reply), secs)?;
            let audit_prompt = if audit { Some(engine::audit_plan(&cfg, &Db::load(cfg.programs_path(), cfg.islands)?, p.id)?) } else { None };
            println!(
                "{}",
                nanoevolve::json!({"id": p.id, "ok": p.eval.ok, "stage": p.eval.stage, "score": p.eval.score, "scenarios": p.eval.scenarios, "lines": p.lines_changed,
                    "confirmed_runs": p.eval.metrics.get("score_runs"), "audit": audit, "audit_prompt": audit_prompt,
                    "audit_model": audit.then(|| cfg.guard.audit_model.clone()), "audit_harness": audit.then(|| cfg.guard.audit_harness.clone())})
            );
        }
        "audit-plan" => {
            let id: usize = arg(&argv, 3, "program id")?;
            println!(
                "{}",
                nanoevolve::json!({"id": id, "prompt": engine::audit_plan(&cfg, &Db::load(cfg.programs_path(), cfg.islands)?, id)?, "model": cfg.guard.audit_model, "harness": cfg.guard.audit_harness})
            );
        }
        "audit" => {
            let id: usize = arg(&argv, 3, "program id")?;
            let file: String = arg(&argv, 4, "verdict file")?;
            let text = fs::read_to_string(&file)?;
            let mut v = guard::parse_verdict(&text).unwrap_or_else(|| guard::Verdict {
                verdict: "suspect".into(),
                reasons: vec![format!("the reviewer gave no verdict: {}", clip(text.trim(), 300))],
                model: String::new(),
            });
            if let Some(m) = argv.get(5) {
                v.model = m.clone();
            }
            let p = engine::audit_record(&cfg, id, &v)?;
            println!("{}", nanoevolve::json!({"id": id, "verdict": v.verdict, "ok": p.eval.ok, "counts": counts(&p), "reasons": v.reasons}));
        }
        "insights" => println!("{}", engine::run_insights(&cfg)?),
        "insights-plan" => {
            let path = cfg.work_dir.join("insights").join("prompt.md");
            fs::create_dir_all(path.parent().ok_or("no parent")?)?;
            fs::write(&path, engine::insights_prompt(&cfg, &Db::open(&cfg)?))?;
            println!("{}", nanoevolve::json!({"prompt": path, "lessons": engine::insights_path(&cfg)}));
        }
        "refit" => {
            let mut db = Db::open(&cfg)?;
            engine::after_eval(&cfg, &mut db, None)?;
            engine::write_report(&cfg, &db)?;
            print!("{}", fs::read_to_string(cfg.work_dir.join("ratings.json")).unwrap_or_default());
        }
        "surveys" => {
            let mut db = Db::open(&cfg)?;
            engine::after_eval(&cfg, &mut db, None)?;
            let r = prefs::load_ratings(&cfg.work_dir).ok_or("no ratings: this target has no preferences section")?;
            for s in engine::write_surveys(&cfg, &db, &r)? {
                println!(
                    "{}",
                    nanoevolve::json!({"id": s.id, "path": cfg.work_dir.join("surveys/pending").join(format!("{}.json", s.id)), "a": s.hidden.a_program, "b": s.hidden.b_program, "item": s.item, "reason": s.hidden.reason})
                );
            }
        }
        other => return Err(format!("unknown command {other:?}\n\n{USAGE}").into()),
    }
    Ok(())
}
