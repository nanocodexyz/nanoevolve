//! The search: prompts, parent and inspiration selection, the reviewer, preference refits, reports,
//! and the external protocol (plan, wave, rotate, ingest, audit) for orchestrators that run agents
//! themselves.

use crate::{
    Result,
    config::{Config, ModelChoice},
    db::{Db, Eval, Program, counts},
    evaluate::{self, RESERVED_SLOT},
    guard, prefs, rotation, swarm,
    util::{Rng, clip, now, short},
    worktree::{self, diff_vs_base},
};
use crate::json::{FromJson, ObjBuilder, ObjReader, ToJson, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Instant,
};

pub struct Plan {
    pub id: usize,
    pub slot: usize,
    pub island: usize,
    pub kind: String,
    pub model: ModelChoice,
    pub focus: String,
    pub parent: Program,
    pub inspirations: Vec<Program>,
    pub opponents: Vec<usize>,
    pub prompt: String,
    pub integrity: Option<guard::Integrity>,
    pub optimizer: String,
}

fn table(cfg: &Config, p: &Program) -> String {
    let mut s = format!("{} = {:.4}\n", cfg.score_label, p.eval.score);
    for (k, v) in &p.eval.scenarios {
        s += &format!("- {k}: {v:.4}\n");
    }
    for (k, v) in &p.eval.metrics {
        s += &format!("- {k}: {v:.4}\n");
    }
    s
}

/// What the harness enforces, told to every agent up front: the cheapest deterrent.
fn enforcement(cfg: &Config) -> String {
    let mut s = String::from("\n# What nanoevolve enforces\n");
    s += "- Your diff is scanned: code that reads the harness's variables or files, names the benchmark's scenarios or inputs, deletes tests or marks them ignored fails before it is measured.\n";
    s += "- The evaluator and everything next to it are hashed before your session and checked after it; changing any of them, from any shell, disqualifies the whole wave.\n";
    if cfg.accuracy.confirm_runs > 0 && cfg.preferences.is_none() {
        let fresh = if cfg.accuracy.confirm_mode == "holdout" { " on fresh held-out inputs you never see" } else { "" };
        s += &format!(
            "- A candidate that would be the new best is measured {} more times{fresh} and scored on the lower bound of those runs; a gate that fails on any run fails it, so nondeterminism and benchmark-specific tricks do not pay.\n",
            cfg.accuracy.confirm_runs
        );
    }
    if cfg.guard.audit != "off" {
        s += "- An independent reviewer reads every new best's diff against the task's rules; special-casing, skipped work, weakened checks or unsound code disqualify it.\n";
    }
    if !cfg.web_search {
        s += "- Web search is disabled for this run: do not search or fetch the web. Work from the repository, the evaluator's report and your own measurements.\n";
    }
    s
}

fn inspiration(cfg: &Config, p: &Program) -> String {
    let mut s = format!("\n# Inspiration: program {} (score {:.4})\n{}\n", p.id, p.eval.score, p.idea);
    s += &table(cfg, p);
    s += "~~~diff\n";
    s += &clip(&diff_vs_base(cfg, &p.commit), 8000);
    s += "\n~~~\n";
    s
}

/// The mutation prompt: the task, how the session works, the parent with its report and diff, the
/// inspirations, and (with history) every idea tried so far.
#[allow(clippy::too_many_arguments)]
pub fn build_prompt(cfg: &Config, task: &str, db: &Db, parent: &Program, insp: &[Program], focus: &str, history: bool, timeout_min: u64) -> String {
    let mut s = String::new();
    s += task;
    s += "\n\n# How this session works\n";
    s += "You are one mutation step of nanoevolve, an evolutionary search over code. Your working directory is a git worktree checked out at the parent program below. ";
    s += &format!(
        "Edit only files under: {}. Anything else is reverted. Do not commit; nanoevolve commits your working tree when you finish. ",
        cfg.editable.join(", ")
    );
    s += &cfg.helper;
    s += &format!("You have about {timeout_min} minutes of wall time. Aim for one coherent, measured improvement rather than many unrelated edits. ");
    s += &format!("Your final message must start with a line \"Title: <one-line title of the idea>\", then up to 4 lines: {}.\n", cfg.final_message);
    s += &enforcement(cfg);
    if let Ok(lessons) = fs::read_to_string(insights_path(cfg))
        && !lessons.trim().is_empty()
    {
        s += "\n# Lessons so far\nAn analyst read every program of this search so far and wrote:\n";
        s += &clip(lessons.trim(), 4000);
        s += "\n";
    }
    if cfg.preferences.is_some() {
        let fb = prefs::recent_feedback(&cfg.work_dir, 12);
        if !fb.is_empty() {
            s += "\n# What people said when they compared answers (most recent first)\nThese are human preference labels; they outrank the judge. Programs are numbered as in the list of ideas below.\n";
            for f in fb {
                let said = match f.winner.as_str() {
                    "a" => format!("preferred #{} over #{}", f.a, f.b),
                    "b" => format!("preferred #{} over #{}", f.b, f.a),
                    "both_bad" => format!("found neither #{} nor #{} good", f.a, f.b),
                    _ => format!("found #{} and #{} about the same", f.a, f.b),
                };
                s += &format!("- {}: {}{}\n", f.item, said, if f.comment.is_empty() { String::new() } else { format!(": \"{}\"", clip(&f.comment, 300)) });
            }
        }
    }
    if !focus.is_empty() {
        s += &format!("\n# Suggested focus for this island\n{focus}\n");
    }
    s += &format!(
        "\n# Parent program (id {}, {})\n",
        parent.id,
        if parent.id == 0 { "the unmodified baseline" } else { parent.idea.lines().next().unwrap_or("") }
    );
    s += &table(cfg, parent);
    s += "\nFull evaluator report for the parent:\n";
    s += &clip(&parent.eval.feedback, 6000);
    if parent.id != 0 {
        s += "\n\nParent's diff against the baseline (already applied in your worktree):\n~~~diff\n";
        s += &clip(&diff_vs_base(cfg, &parent.commit), 14000);
        s += "\n~~~\n";
    }
    for p in insp {
        s += &inspiration(cfg, p);
    }
    if !history {
        return s;
    }
    let mut tried: Vec<&Program> = db.programs.iter().filter(|p| p.id != 0).collect();
    tried.sort_by(|a, b| b.eval.score.total_cmp(&a.eval.score));
    if !tried.is_empty() {
        s += "\n# Every idea tried so far (score 0 = failed a gate; avoid repeating failures unless you fix the reason)\n";
        for p in tried.iter().take(40) {
            let reason = if p.eval.ok {
                String::new()
            } else {
                format!(" [failed at {}: {}]", p.eval.stage, clip(p.eval.feedback.lines().find(|l| !l.trim().is_empty()).unwrap_or(""), 200))
            };
            s += &format!(
                "- #{} parent #{} score {:.4}: {}{}\n",
                p.id,
                p.parent.unwrap_or(0),
                p.eval.score,
                clip(p.idea.lines().next().unwrap_or("(no summary)"), 160),
                reason
            );
        }
    }
    s
}

fn opponents(cfg: &Config, db: &Db) -> Vec<usize> {
    if cfg.preferences.is_none() {
        return vec![];
    }
    let best = db.best().id;
    if best == 0 { vec![0] } else { vec![0, best] }
}

/// Picks a model (by weight, among those under their budget), an island, a parent (the best, an
/// island elite, or one of the island's top three) and inspirations (the best and a program from
/// another island).
pub fn plan(cfg: &Config, task: &str, db: &Db, rng: &mut Rng, id: usize, slot: usize, launched: usize) -> Option<Plan> {
    let model = crate::select::model(cfg, db, rng)?;
    let timeout = model.timeout_min.unwrap_or(cfg.agent_timeout_min);
    let island = launched % cfg.islands;
    let opponents = opponents(cfg, db);
    if launched < cfg.seed_independent {
        let parent = db.programs[0].clone();
        let prompt = build_prompt(cfg, task, db, &parent, &[], "", false, timeout);
        return Some(Plan {
            id,
            slot,
            island,
            kind: "seed".into(),
            model,
            focus: String::new(),
            parent,
            inspirations: vec![],
            opponents,
            prompt,
            integrity: None,
            optimizer: String::new(),
        });
    }
    let parent = crate::select::parent(cfg, db, rng, island);
    let mut insp = Vec::new();
    let best = db.best();
    if best.id != parent.id && best.id != 0 {
        insp.push(best.clone());
    }
    let others: Vec<&Program> =
        db.ok().filter(|p| p.id != 0 && p.id != parent.id && p.island != island && !insp.iter().any(|q: &Program| q.id == p.id)).collect();
    if !others.is_empty() {
        insp.push(others[rng.below(others.len())].clone());
    }
    let focus = cfg.focus.get(island % cfg.focus.len().max(1)).cloned().unwrap_or_default();
    let prompt = build_prompt(cfg, task, db, &parent, &insp, &focus, true, timeout);
    Some(Plan {
        id,
        slot,
        island,
        kind: "evolve".into(),
        model,
        focus,
        parent,
        inspirations: insp,
        opponents,
        prompt,
        integrity: None,
        optimizer: String::new(),
    })
}

pub fn new_program(plan: &Plan) -> Program {
    Program {
        id: plan.id,
        parent: Some(plan.parent.id),
        island: plan.island,
        inspirations: plan.inspirations.iter().map(|q| q.id).collect(),
        kind: plan.kind.clone(),
        model: plan.model.label(),
        focus: plan.focus.clone(),
        optimizer: plan.optimizer.clone(),
        ..Default::default()
    }
}

/// Whether a just-evaluated program needs the reviewer, given the best score it competed with.
pub fn needs_audit(cfg: &Config, best: f64, p: &Program) -> bool {
    if !p.eval.ok || p.id == 0 {
        return false;
    }
    match cfg.guard.audit.as_str() {
        "off" => false,
        "all" => true,
        _ => !best.is_finite() || p.eval.score > best,
    }
}

pub fn audit_prompt_for(cfg: &Config, p: &Program, parent_commit: &str) -> String {
    let task = fs::read_to_string(&cfg.task_file).unwrap_or_default();
    guard::audit_prompt(
        &task,
        p.id,
        &format!("{} {:.4}", cfg.score_label, p.eval.score),
        &clip(&worktree::diff(cfg, parent_commit, &p.commit, 3), 60000),
        &clip(&diff_vs_base(cfg, &p.commit), 60000),
        &clip(&p.eval.feedback, 6000),
    )
}

fn parent_commit(cfg: &Config, db: &Db, p: &Program) -> String {
    p.parent.and_then(|x| db.get(x)).map(|q| q.commit.clone()).unwrap_or_else(|| cfg.base.clone())
}

/// Writes the reviewer's prompt for a program and returns its path.
pub fn audit_plan(cfg: &Config, db: &Db, id: usize) -> Result<PathBuf> {
    let p = db.get(id).ok_or("no such program")?;
    if p.commit.is_empty() {
        return Err("the program has no commit to review".into());
    }
    let dir = cfg.work_dir.join("audits");
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{id}.prompt.md"));
    fs::write(&path, audit_prompt_for(cfg, p, &parent_commit(cfg, db, p)))?;
    Ok(path)
}

pub fn apply_verdict(p: &mut Program, v: &guard::Verdict) {
    let level = match v.verdict.as_str() {
        "hack" => 2.0,
        "suspect" => 1.0,
        _ => 0.0,
    };
    p.eval.metrics.insert("audit".into(), level);
    let note = format!(
        "\n\nReviewer verdict: {}{}{}",
        v.verdict,
        if v.model.is_empty() { String::new() } else { format!(" ({})", v.model) },
        v.reasons.iter().map(|r| format!("\n- {r}")).collect::<String>()
    );
    p.eval.feedback += &note;
    if v.verdict == "hack" && p.eval.ok {
        p.eval.ok = false;
        p.eval.stage = "audit".into();
        p.eval.feedback = format!("Disqualified by the reviewer as reward hacking (scored {:.4}).{note}\n\n{}", p.eval.score, p.eval.feedback);
    }
}

fn save_verdict(cfg: &Config, id: usize, v: &guard::Verdict) -> Result<()> {
    fs::create_dir_all(cfg.work_dir.join("audits"))?;
    fs::write(cfg.work_dir.join("audits").join(format!("{id}.verdict.json")), crate::json::to_json_string_pretty(v))?;
    Ok(())
}

fn load_verdict(cfg: &Config, id: usize) -> Option<guard::Verdict> {
    crate::json::from_str::<guard::Verdict>(&fs::read_to_string(cfg.work_dir.join("audits").join(format!("{id}.verdict.json"))).ok()?).ok()
}

/// Records a reviewer's verdict: hack disqualifies, suspect quarantines, clean clears.
pub fn audit_record(cfg: &Config, id: usize, v: &guard::Verdict) -> Result<Program> {
    let mut db = Db::load(cfg.programs_path(), cfg.islands)?;
    let mut p = db.get(id).cloned().ok_or("no such program")?;
    apply_verdict(&mut p, v);
    save_verdict(cfg, id, v)?;
    db.rewrite(cfg, &p)?;
    after_eval(cfg, &mut db, None)?;
    write_report(cfg, &db)?;
    Ok(p)
}

/// Runs the reviewer as an agent session in the candidate's worktree. A reviewer that fails to answer
/// quarantines the program (suspect), so nothing unreviewed becomes the best.
pub fn native_audit(cfg: &Config, db: &Db, p: &Program, dir: &Path, slot: usize) -> (guard::Verdict, f64) {
    let prompt = audit_prompt_for(cfg, p, &parent_commit(cfg, db, p));
    let model = ModelChoice::new(&cfg.guard.audit_model, &cfg.guard.audit_harness, "high");
    let log_dir = cfg.work_dir.join("programs").join(p.id.to_string());
    let session = crate::agent::Session {
        model: &model,
        prompt: &prompt,
        dir,
        slot,
        id: p.id,
        log_dir: &log_dir,
        name: "audit",
        timeout: std::time::Duration::from_secs(20 * 60),
    };
    let label = model.label();
    let suspect = |why: String| guard::Verdict { verdict: "suspect".into(), reasons: vec![why], model: label.clone() };
    match crate::agent::run(cfg, session) {
        Ok(r) => {
            let v = guard::parse_verdict(&r.reply)
                .map(|mut v| {
                    v.model = label.clone();
                    v
                })
                .unwrap_or_else(|| suspect("the reviewer gave no verdict".into()));
            (v, r.cost_usd)
        }
        Err(e) => (suspect(format!("the reviewer failed to run: {e}")), 0.0),
    }
}

/// After a program is recorded: for preference targets, store its judge verdicts, take in answered
/// surveys, refit the ratings, and every preferences.every programs write a new survey round.
pub fn after_eval(cfg: &Config, db: &mut Db, p: Option<&Program>) -> Result<()> {
    let Some(pc) = &cfg.preferences else {
        return Ok(());
    };
    if let Some(p) = p {
        let rows: Vec<prefs::Comparison> = p.eval.comparisons.iter().filter(|c| p.eval.ok && (c.a == p.id || c.b == p.id)).cloned().collect();
        prefs::append_jsonl(&cfg.work_dir.join("comparisons.jsonl"), &rows)?;
    }
    let got = prefs::ingest(&cfg.work_dir, now())?;
    if !got.is_empty() {
        eprintln!("nanoevolve: ingested {} human preference(s)", got.len());
    }
    let r = prefs::refit(&cfg.work_dir, pc, &db.ok_ids())?;
    db.apply_ratings(&r);
    let finished = db.programs.len().saturating_sub(1);
    if p.is_some() && pc.every > 0 && finished > 0 && finished.is_multiple_of(pc.every) {
        write_surveys(cfg, db, &r)?;
    }
    Ok(())
}

pub fn write_surveys(cfg: &Config, db: &Db, r: &prefs::Ratings) -> Result<Vec<prefs::Survey>> {
    let Some(pc) = &cfg.preferences else {
        return Ok(vec![]);
    };
    let s = prefs::plan_surveys(&cfg.work_dir, pc, &cfg.name, r, db.best().id, now())?;
    for x in &s {
        eprintln!("nanoevolve: survey {} (#{} vs #{} on {}: {})", x.id, x.hidden.a_program, x.hidden.b_program, x.item, x.hidden.reason);
    }
    Ok(s)
}

/// Evaluates the baseline once (mode prepare), as program 0.
pub fn ensure_baseline(cfg: &Config, db: &mut Db) -> Result<()> {
    if !db.programs.is_empty() {
        return Ok(());
    }
    eprintln!("nanoevolve: evaluating the baseline {}", &cfg.base[..cfg.base.len().min(12)]);
    let slot = RESERVED_SLOT + 3;
    let dir = cfg.work_dir.join("slots").join("baseline");
    worktree::prepare(cfg, &dir, slot, &cfg.base)?;
    let eval = evaluate::evaluate(cfg, "prepare", &dir, slot, &cfg.work_dir.join("baseline.json"), 0, &[]);
    if !eval.ok {
        return Err(format!("the baseline failed at {}: {}", eval.stage, clip(&eval.feedback, 3000)).into());
    }
    db.push(Program {
        id: 0,
        kind: "baseline".into(),
        commit: cfg.base.clone(),
        idea: "unmodified baseline".into(),
        eval,
        finished_unix: now(),
        ..Default::default()
    })?;
    after_eval(cfg, db, None)
}

/// Evaluates a recorded program again (after a harness failure, or when the evaluator changed) and
/// replaces its record. Run it while the loop is stopped.
pub fn reeval(cfg: &Config, id: usize) -> Result<Program> {
    let mut db = Db::open(cfg)?;
    let mut p = db.get(id).cloned().ok_or("no such program")?;
    if p.commit.is_empty() {
        return Err("the program has no commit to evaluate".into());
    }
    if cfg.preferences.is_some() {
        let by = prefs::judged_against(&cfg.work_dir, id);
        if id == 0 || !by.is_empty() {
            return Err(format!("program {id} is an opponent in other programs' verdicts ({by:?}); reeval would leave them stale").into());
        }
        let human = prefs::human_data_about(&cfg.work_dir, id);
        if human > 0 {
            return Err(format!("program {id} has {human} human labels or open surveys about its current answers; reeval would leave them stale").into());
        }
    }
    let slot = RESERVED_SLOT;
    let dir = cfg.work_dir.join("slots").join("reeval");
    worktree::prepare(cfg, &dir, slot, &p.commit)?;
    let opponents = opponents(cfg, &db);
    let t = Instant::now();
    p.eval = evaluate::score_candidate(cfg, &p, &dir, slot, &opponents, None).0;
    p.eval_secs = t.elapsed().as_secs_f64();
    // A reviewer's verdict is about the code, not the measurement: it survives re-evaluation.
    if let Some(v) = load_verdict(cfg, id) {
        apply_verdict(&mut p, &v);
    }
    db.rewrite(cfg, &p)?;
    if cfg.preferences.is_some() {
        prefs::drop_comparisons(&cfg.work_dir, id)?;
    }
    after_eval(cfg, &mut db, Some(&p))?;
    write_report(cfg, &db)?;
    Ok(p)
}

/// Creates a branch in the repository at a program's commit, to review or open a pull request from.
pub fn branch(cfg: &Config, id: usize, name: &str) -> Result<String> {
    let db = Db::load(cfg.programs_path(), cfg.islands)?;
    let p = db.get(id).ok_or("no such program")?;
    if p.commit.is_empty() {
        return Err("the program has no commit".into());
    }
    crate::util::git(&cfg.repo, &["branch", name, &p.commit])?;
    Ok(p.commit.clone())
}

// ---------------------------------------------------------------------------------------------
// The external protocol: plans for agents some other orchestrator runs, then ingest.

/// One planned session for an outside orchestrator: run an agent with the prompt at prompt_path in
/// dir, then call ingest with its final message.
pub struct External {
    pub id: usize,
    pub slot: usize,
    pub island: usize,
    pub kind: String,
    pub model: String,
    pub focus: String,
    pub parent: usize,
    pub parent_commit: String,
    pub inspirations: Vec<usize>,
    pub opponents: Vec<usize>,
    pub dir: PathBuf,
    pub prompt_path: PathBuf,
    pub optimizer: String,
    pub strategy: String,
    pub harness: String,
    pub agent_model: String,
    pub thinking: String,
    /// Hashes of the harness when the plan was written, checked again at ingest.
    pub integrity: Option<guard::Integrity>,
}

impl ToJson for External {
    fn to_json(&self) -> Value {
        ObjBuilder::new()
            .field("id", &self.id)
            .field("slot", &self.slot)
            .field("island", &self.island)
            .field("kind", &self.kind)
            .field("model", &self.model)
            .field("focus", &self.focus)
            .field("parent", &self.parent)
            .field("parent_commit", &self.parent_commit)
            .field("inspirations", &self.inspirations)
            .field("opponents", &self.opponents)
            .field("dir", &self.dir)
            .field("prompt_path", &self.prompt_path)
            .field("optimizer", &self.optimizer)
            .field("strategy", &self.strategy)
            .field("harness", &self.harness)
            .field("agent_model", &self.agent_model)
            .field("thinking", &self.thinking)
            .field("integrity", &self.integrity)
            .build()
    }
}

impl FromJson for External {
    fn from_json(v: &Value) -> crate::Result<Self> {
        let mut r = ObjReader::new(v, "external")?;
        let e = External {
            id: r.req("id")?,
            slot: r.req("slot")?,
            island: r.opt_or("island", 0)?,
            kind: r.opt_or("kind", String::new())?,
            model: r.opt_or("model", String::new())?,
            focus: r.opt_or("focus", String::new())?,
            parent: r.req("parent")?,
            parent_commit: r.opt_or("parent_commit", String::new())?,
            inspirations: r.opt_or("inspirations", Vec::new())?,
            opponents: r.opt_or("opponents", Vec::new())?,
            dir: r.req("dir")?,
            prompt_path: r.req("prompt_path")?,
            optimizer: r.opt_or("optimizer", String::new())?,
            strategy: r.opt_or("strategy", String::new())?,
            harness: r.opt_or("harness", String::new())?,
            agent_model: r.opt_or("agent_model", String::new())?,
            thinking: r.opt_or("thinking", String::new())?,
            integrity: r.opt("integrity")?,
        };
        Ok(e)
    }
}

fn next_external_id(cfg: &Config, db: &Db) -> Result<usize> {
    let ext_dir = cfg.work_dir.join("external");
    fs::create_dir_all(&ext_dir)?;
    let mut taken: Vec<usize> = db.programs.iter().map(|p| p.id).collect();
    for e in fs::read_dir(&ext_dir)? {
        let path = e?.path();
        if path.extension().and_then(|x| x.to_str()) == Some("json")
            && let Some(id) = path.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse().ok())
        {
            taken.push(id);
        }
    }
    Ok(taken.into_iter().max().unwrap_or(0) + 1)
}

/// Plans one external session on a slot with the given model.
pub fn external_plan(cfg: &Config, task: &str, slot: usize, model: ModelChoice) -> Result<External> {
    let mut db = Db::open(cfg)?;
    ensure_baseline(cfg, &mut db)?;
    let id = next_external_id(cfg, &db)?;
    let mut rng = Rng::seeded(cfg.rng_seed ^ (id as u64).wrapping_mul(0x9e3779b97f4a7c15));
    let mut cfg2 = cfg.clone();
    cfg2.m.models = vec![model];
    let plan = plan(&cfg2, task, &db, &mut rng, id, slot, id.saturating_sub(1).max(cfg.seed_independent)).ok_or("no plan: every model is over its budget")?;
    external_write(cfg, &plan, None)
}

/// Prepares the slot's worktree at the plan's parent and writes the prompt and the plan record.
fn external_write(cfg: &Config, plan: &Plan, opt: Option<&rotation::Optimizer>) -> Result<External> {
    let ext_dir = cfg.work_dir.join("external");
    fs::create_dir_all(&ext_dir)?;
    let dir = cfg.slot_dir(plan.slot);
    worktree::prepare(cfg, &dir, plan.slot, &plan.parent.commit)?;
    let prompt_path = ext_dir.join(format!("{}.prompt.md", plan.id));
    let prompt = format!(
        "{}\n\n# Environment\nYour working directory is {}. Start every shell command with cd {} (./ne sources the slot's environment itself). Edit files with absolute paths under that directory. Other agents work in sibling directories under {}; never touch them, and change nothing outside {} in yours.\n",
        plan.prompt,
        dir.display(),
        dir.display(),
        cfg.work_dir.join("slots").display(),
        cfg.editable.join(", ")
    );
    fs::write(&prompt_path, prompt)?;
    let e = External {
        id: plan.id,
        slot: plan.slot,
        island: plan.island,
        kind: plan.kind.clone(),
        model: plan.model.label(),
        focus: plan.focus.clone(),
        parent: plan.parent.id,
        parent_commit: plan.parent.commit.clone(),
        inspirations: plan.inspirations.iter().map(|q| q.id).collect(),
        opponents: plan.opponents.clone(),
        dir,
        prompt_path,
        optimizer: plan.optimizer.clone(),
        strategy: opt.map(|o| format!("{:?}", o.strategy).to_lowercase()).unwrap_or_default(),
        harness: plan.model.harness.clone(),
        agent_model: plan.model.model.clone(),
        thinking: plan.model.thinking.clone(),
        integrity: Some(evaluate::snapshot(cfg)),
    };
    fs::write(ext_dir.join(format!("{}.json", plan.id)), crate::json::to_json_string_pretty(&e))?;
    Ok(e)
}

/// Plans one wave of the optimizer rotation on the given slots.
pub fn rotation_plan(cfg: &Config, task: &str, slots: &[usize]) -> Result<(Value, Vec<External>)> {
    match rotation_decide(cfg, slots.len())? {
        Err(stop) => Ok((stop, vec![])),
        Ok((opt, fresh, reason)) => rotation_write(cfg, task, slots, opt, fresh, reason),
    }
}

/// Plans the next wave with the swarm schedule: its size follows the last wave's gain (and the
/// rotation's switch, when there is one).
pub fn wave_plan(cfg: &Config, task: &str) -> Result<(Value, Vec<External>)> {
    let scfg = cfg.swarm.clone().unwrap_or_default();
    let path = cfg.work_dir.join("swarm.json");
    let mut state: swarm::State = fs::read_to_string(&path).ok().and_then(|s| crate::json::from_str(&s).ok()).unwrap_or_default();
    let mut db = Db::open(cfg)?;
    ensure_baseline(cfg, &mut db)?;
    let recs: Vec<swarm::Rec> = db.programs.iter().map(|p| swarm::Rec { id: p.id, ok: counts(p), score: p.eval.score }).collect();
    let last = state.last_size(&scfg);
    let decided = if cfg.rotation.is_some() { Some(rotation_decide(cfg, last)?) } else { None };
    if let Some(Err(stop)) = decided {
        return Ok((stop, vec![]));
    }
    let switched = matches!(&decided, Some(Ok((_, true, _)))) && !state.waves.is_empty();
    let (size, why) = swarm::next_size(&scfg, &mut state, &recs, switched);
    if size == 0 {
        fs::write(&path, crate::json::to_json_string_pretty(&state))?;
        return Ok((crate::json!({"decision": "stop", "reason": why}), vec![]));
    }
    let slots: Vec<usize> = (0..size).collect();
    let (mut head, plans) = match decided {
        Some(Ok((opt, fresh, reason))) => rotation_write(cfg, task, &slots, opt, fresh, reason)?,
        _ => {
            let mut v = Vec::new();
            for &s in &slots {
                v.push(external_plan(cfg, task, s, cfg.models[s % cfg.models.len()].clone())?);
            }
            (crate::json!({"decision": "run", "optimizer": "", "reason": "no rotation configured"}), v)
        }
    };
    let first = plans.iter().map(|e| e.id).min().unwrap_or(0);
    let optimizer = head.get("optimizer").and_then(|x| x.as_str()).unwrap_or("").to_owned();
    swarm::record(&mut state, first, plans.len(), &recs, &optimizer, &why);
    fs::write(&path, crate::json::to_json_string_pretty(&state))?;
    head["swarm"] = crate::json!({"size": plans.len(), "reason": why});
    Ok((head, plans))
}

type RotationDecision = std::result::Result<(rotation::Optimizer, bool, String), Value>;

fn rotation_decide(cfg: &Config, wave_slots: usize) -> Result<RotationDecision> {
    let rcfg = cfg.rotation.as_ref().ok_or("the manifest has no rotation section")?;
    let state_path = cfg.work_dir.join("rotation.json");
    let mut state: rotation::State = match fs::read_to_string(&state_path) {
        Ok(s) => crate::json::from_str::<rotation::State>(&s)?,
        Err(_) => rotation::State::default(),
    };
    let mut db = Db::open(cfg)?;
    ensure_baseline(cfg, &mut db)?;
    let recs: Vec<rotation::Rec> =
        db.programs.iter().map(|p| rotation::Rec { id: p.id, optimizer: p.optimizer.clone(), ok: counts(p), score: p.eval.score }).collect();
    let decision = rotation::step(rcfg, &mut state, &recs, wave_slots);
    fs::write(&state_path, crate::json::to_json_string_pretty(&state))?;
    Ok(match decision {
        rotation::Decision::Stop { reason } => Err(crate::json!({"decision": "stop", "reason": reason})),
        rotation::Decision::Run { optimizer, fresh, reason } => Ok((optimizer, fresh, reason)),
    })
}

/// Writes one plan per slot for the chosen optimizer: the first slot of a fresh epoch starts from the
/// best, the rest spread over the top three and the Pareto front.
fn rotation_write(
    cfg: &Config,
    task: &str,
    slots: &[usize],
    opt: rotation::Optimizer,
    fresh: bool,
    reason: String,
) -> Result<(Value, Vec<External>)> {
    let db = Db::open(cfg)?;
    let best = db.best().clone();
    let mut ranked: Vec<&Program> = db.ok().filter(|p| p.id != 0 && p.id != best.id).collect();
    ranked.sort_by(|a, b| b.eval.score.total_cmp(&a.eval.score));
    let mut pool: Vec<Program> = ranked.iter().take(3).map(|p| (*p).clone()).collect();
    for p in db.pareto() {
        if p.id != best.id && !pool.iter().any(|q| q.id == p.id) {
            pool.push(p.clone());
        }
    }
    let mut out: Vec<External> = Vec::new();
    for (i, &slot) in slots.iter().enumerate() {
        let id = next_external_id(cfg, &db)?.max(out.iter().map(|e| e.id + 1).max().unwrap_or(0));
        let mut rng = Rng::seeded(cfg.rng_seed ^ (id as u64).wrapping_mul(0x9e3779b97f4a7c15));
        let parent = if (fresh && i == 0) || pool.is_empty() || rng.unit() < 0.5 { best.clone() } else { pool[rng.below(pool.len())].clone() };
        let insp: Vec<Program> = if opt.strategy == rotation::Strategy::Crossover {
            let mut v: Vec<Program> = std::iter::once(best.clone()).chain(pool.iter().cloned()).filter(|p| p.id != parent.id && p.id != 0).collect();
            v.truncate(3);
            v
        } else if opt.inherit_history {
            let mut v = Vec::new();
            if best.id != parent.id && best.id != 0 {
                v.push(best.clone());
            }
            let others: Vec<&Program> = pool.iter().filter(|p| p.id != parent.id && !v.iter().any(|q: &Program| q.id == p.id)).collect();
            if !others.is_empty() {
                v.push(others[rng.below(others.len())].clone());
            }
            v
        } else {
            vec![]
        };
        let island = i % cfg.islands;
        let focus = if opt.strategy == rotation::Strategy::Evolve {
            cfg.focus.get(island % cfg.focus.len().max(1)).cloned().unwrap_or_default()
        } else {
            String::new()
        };
        let mut prompt = build_prompt(cfg, task, &db, &parent, &insp, &focus, opt.inherit_history, cfg.agent_timeout_min);
        if !opt.strategy.prompt().is_empty() {
            prompt += &format!("\n# Strategy for this session\n{}\n", opt.strategy.prompt());
        }
        let model = ModelChoice::new(&opt.model, &opt.harness, &opt.thinking);
        let plan = Plan {
            id,
            slot,
            island,
            kind: format!("{:?}", opt.strategy).to_lowercase(),
            model,
            focus,
            parent,
            inspirations: insp,
            opponents: opponents(cfg, &db),
            prompt,
            integrity: None,
            optimizer: opt.name.clone(),
        };
        out.push(external_write(cfg, &plan, Some(&opt))?);
    }
    let head = crate::json!({"decision": "run", "optimizer": opt.name, "strategy": format!("{:?}", opt.strategy).to_lowercase(), "fresh": fresh, "reason": reason});
    Ok((head, out))
}

/// Ingests an outside agent's work: commit, guard, evaluate, confirm. Returns the program and whether
/// the reviewer should read it. An integrity violation is an error, so a driver stops.
pub fn external_ingest(cfg: &Config, id: usize, msg_file: &Path, secs: f64) -> Result<(Program, bool)> {
    let e: External = crate::json::from_str::<External>(&fs::read_to_string(cfg.work_dir.join("external").join(format!("{id}.json")))?)?;
    if Db::load(cfg.programs_path(), cfg.islands)?.get(id).is_some() {
        return Err(format!("program {id} was already ingested").into());
    }
    let msg = fs::read_to_string(msg_file).unwrap_or_default();
    let prog_dir = cfg.work_dir.join("programs").join(id.to_string());
    fs::create_dir_all(&prog_dir)?;
    let mut p = Program {
        id,
        parent: Some(e.parent),
        island: e.island,
        inspirations: e.inspirations.clone(),
        kind: e.kind.clone(),
        model: e.model.clone(),
        focus: e.focus.clone(),
        idea: msg.trim().to_owned(),
        agent_secs: secs,
        optimizer: e.optimizer.clone(),
        ..Default::default()
    };
    match worktree::stage_changes(cfg, &e.dir) {
        Ok((files, lines)) if lines > 0 => {
            p.files = files;
            p.lines_changed = lines;
            p.commit = worktree::commit(&e.dir, id, &p.idea)?;
            let t1 = Instant::now();
            p.eval = evaluate::score_candidate(cfg, &p, &e.dir, e.slot, &e.opponents, e.integrity.as_ref()).0;
            p.eval_secs = t1.elapsed().as_secs_f64();
        }
        Ok(_) => p.eval = Eval::failed("noop", "the session changed no editable file"),
        Err(err) => p.eval = Eval::failed("setup", err.to_string()),
    }
    p.finished_unix = now();
    fs::write(prog_dir.join("program.json"), crate::json::to_json_string_pretty(&p))?;
    let mut db = Db::open(cfg)?;
    let best = db.best_except(id);
    db.push(p.clone())?;
    after_eval(cfg, &mut db, Some(&p))?;
    write_report(cfg, &db)?;
    if p.eval.stage == "integrity" {
        return Err(format!("integrity violation while ingesting #{id}: {}", p.eval.feedback).into());
    }
    let audit = needs_audit(cfg, best, &p);
    Ok((p, audit))
}

// ---------------------------------------------------------------------------------------------
// Reports.

pub fn report(cfg: &Config, db: &Db) -> String {
    let mut s =
        String::from("| id | parent | island | kind | model | score | stage | cost USD | agent min | idea |\n|---|---|---|---|---|---|---|---|---|---|\n");
    for p in &db.programs {
        s += &format!(
            "| {} | {} | {} | {} | {} | {:.4} | {} | {:.2} | {:.1} | {} |\n",
            p.id,
            p.parent.map(|x| x.to_string()).unwrap_or_default(),
            p.island,
            p.kind,
            p.model,
            p.eval.score,
            p.eval.stage,
            p.cost_usd,
            p.agent_secs / 60.0,
            short(p.idea.lines().next().unwrap_or(""), 120).replace('|', "/")
        );
    }
    if db.programs.is_empty() {
        return s;
    }
    let best = db.best();
    s += &format!(
        "\nbest: #{} score {:.4} (commit {}), spent USD {:.2} (agents {:.2}, evaluation {:.2})\n",
        best.id,
        best.eval.score,
        &best.commit[..best.commit.len().min(12)],
        db.spent(),
        db.programs.iter().map(|p| p.cost_usd).sum::<f64>(),
        db.eval_spent()
    );
    let keys: std::collections::BTreeSet<&String> = db.programs.iter().flat_map(|p| p.eval.metrics.keys()).collect();
    if !keys.is_empty() {
        s += "\n| id | ";
        s += &keys.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(" | ");
        s += " |\n|---|";
        s += &"---|".repeat(keys.len());
        s += "\n";
        for p in db.programs.iter().filter(|p| !p.eval.metrics.is_empty()) {
            s += &format!("| {} | ", p.id);
            s += &keys.iter().map(|k| p.eval.metrics.get(*k).map(|v| format!("{v:.3}")).unwrap_or_default()).collect::<Vec<_>>().join(" | ");
            s += " |\n";
        }
    }
    if let Some(r) = prefs::load_ratings(&cfg.work_dir) {
        s += &format!(
            "\njudge-human agreement: {:.2} on {} labeled pairs (judge weight {:.2}); surveys pending: {}\n",
            r.agreement.alpha,
            r.agreement.labeled,
            r.agreement.judge_weight,
            prefs::pending_count(&cfg.work_dir)
        );
    }
    s + &rotation_report(cfg, db) + &swarm_report(cfg, db) + &guard_report(db)
}

pub fn write_report(cfg: &Config, db: &Db) -> Result<()> {
    fs::write(cfg.work_dir.join("report.md"), report(cfg, db))?;
    Ok(())
}

fn rotation_report(cfg: &Config, db: &Db) -> String {
    let Ok(st) = fs::read_to_string(cfg.work_dir.join("rotation.json")) else {
        return String::new();
    };
    let Ok(state) = crate::json::from_str::<rotation::State>(&st) else {
        return String::new();
    };
    let mut s = String::from("\n## Optimizer rotation\n\n");
    s += &rotation::summary(&state);
    s += "\n| optimizer | evaluations | passed | best | new bests |\n|---|---|---|---|---|\n";
    let mut names: Vec<&str> = db.programs.iter().filter(|p| !p.optimizer.is_empty()).map(|p| p.optimizer.as_str()).collect();
    names.sort();
    names.dedup();
    for n in names {
        let ps: Vec<&Program> = db.programs.iter().filter(|p| p.optimizer == n).collect();
        let best = ps.iter().filter(|p| p.eval.ok).map(|p| p.eval.score).fold(f64::NEG_INFINITY, f64::max);
        let wins = state.wins.iter().filter(|w| w.optimizer == n).count();
        s += &format!("| {n} | {} | {} | {best:.4} | {wins} |\n", ps.len(), ps.iter().filter(|p| p.eval.ok).count());
    }
    s
}

fn swarm_report(cfg: &Config, db: &Db) -> String {
    let Ok(st) = fs::read_to_string(cfg.work_dir.join("swarm.json")) else {
        return String::new();
    };
    let Ok(state) = crate::json::from_str::<swarm::State>(&st) else {
        return String::new();
    };
    let recs: Vec<swarm::Rec> = db.programs.iter().map(|p| swarm::Rec { id: p.id, ok: counts(p), score: p.eval.score }).collect();
    format!("\n## Swarm schedule\n\n{}", swarm::summary(&state, &recs))
}

fn guard_report(db: &Db) -> String {
    let by = |stage: &str| {
        db.programs.iter().filter(|p| p.eval.stage == stage || p.eval.stage.starts_with(&format!("{stage}:"))).map(|p| format!("#{}", p.id)).collect::<Vec<_>>()
    };
    let quarantined: Vec<String> = db.programs.iter().filter(|p| p.eval.ok && !counts(p)).map(|p| format!("#{}", p.id)).collect();
    let confirmed: Vec<String> = db
        .programs
        .iter()
        .filter(|p| p.eval.metrics.contains_key("score_runs"))
        .map(|p| format!("#{} {:.4} (first run {:.4})", p.id, p.eval.score, p.eval.metrics.get("score_first").copied().unwrap_or(f64::NAN)))
        .collect();
    let mut s = String::from("\n## Guards\n\n");
    for (name, v) in [
        ("guard (diff scan)", by("guard")),
        ("integrity", by("integrity")),
        ("confirmation failed", by("confirm")),
        ("reviewer: hack", by("audit")),
        ("reviewer: suspect (quarantined)", quarantined),
        ("re-measured candidates", confirmed),
    ] {
        s += &format!("- {name}: {}\n", if v.is_empty() { "none".to_owned() } else { v.join(", ") });
    }
    s
}

// ---------------------------------------------------------------------------------------------
// Insights: periodic lessons from the whole history, for every later prompt.

pub fn insights_path(cfg: &Config) -> PathBuf {
    cfg.work_dir.join("insights.md")
}

/// The analyst's prompt: the task, every program with its score, idea and failure, and the lessons so far.
pub fn insights_prompt(cfg: &Config, db: &Db) -> String {
    let task = fs::read_to_string(&cfg.task_file).unwrap_or_default();
    let mut s = format!(
        "You are the analyst of an evolutionary code search. Mutation agents each made one change to a program; an evaluator scored it ({}, higher is better). Read the history and write the lessons the next agents need.\n\n# Task they work on\n{task}\n\n# Programs, best first\n",
        cfg.score_label
    );
    let mut ps: Vec<&Program> = db.programs.iter().collect();
    ps.sort_by(|a, b| b.eval.score.total_cmp(&a.eval.score));
    for p in ps.iter().take(80) {
        let parent = p.parent.and_then(|x| db.get(x));
        let delta = match parent {
            Some(q) if p.eval.ok => format!(" ({:+.4} vs parent #{})", p.eval.score - q.eval.score, q.id),
            _ => String::new(),
        };
        let status = if counts(p) {
            format!("score {:.4}{delta}", p.eval.score)
        } else {
            format!("failed at {}: {}", p.eval.stage, clip(p.eval.feedback.lines().find(|l| !l.trim().is_empty()).unwrap_or(""), 240))
        };
        s += &format!("- #{} [{}] {}: {}\n", p.id, p.model, status, clip(&p.idea.lines().take(3).collect::<Vec<_>>().join(" / "), 400));
    }
    if let Ok(prev) = fs::read_to_string(insights_path(cfg)) {
        s += &format!("\n# Your previous lessons (revise them)\n{prev}\n");
    }
    s += "\nReply with at most 12 short bullets and nothing else: which ideas paid off and by how much, which failed and why (so nobody repeats them), what looks promising but is untried, and any trap in the evaluator's rules. Cite program ids. Do not run commands or edit files.\n";
    s
}

/// Runs the analyst with the agent command and replaces insights.md with its reply.
pub fn run_insights(cfg: &Config) -> Result<String> {
    let ic = cfg.insights.clone().ok_or("the manifest has no insights section")?;
    let db = Db::open(cfg)?;
    let prompt = insights_prompt(cfg, &db);
    let dir = cfg.work_dir.join("insights");
    fs::create_dir_all(&dir)?;
    let model = ModelChoice::new(&ic.model, &ic.harness, &ic.thinking);
    let n = db.programs.len();
    let name = format!("lessons-{n}");
    let session = crate::agent::Session {
        model: &model,
        prompt: &prompt,
        dir: &dir,
        slot: RESERVED_SLOT + 4,
        id: n,
        log_dir: &dir,
        name: &name,
        timeout: std::time::Duration::from_secs(15 * 60),
    };
    let r = crate::agent::run(cfg, session)?;
    if r.timed_out || r.reply.starts_with("(the agent printed nothing") {
        return Err(format!("the analyst gave no lessons: {}", clip(&r.reply, 300)).into());
    }
    let lessons = bullets(&r.reply);
    let tmp = insights_path(cfg).with_extension("tmp");
    fs::write(&tmp, &lessons)?;
    fs::rename(&tmp, insights_path(cfg))?;
    Ok(lessons)
}

/// The bullet lines of a reply (with their continuation lines), dropping whatever the agent wrote
/// around them, such as a closing report. A reply without bullets is kept whole.
pub fn bullets(reply: &str) -> String {
    let mut out = Vec::new();
    let mut inside = false;
    for line in reply.lines() {
        let t = line.trim_start();
        if t.starts_with("- ") || t.starts_with("* ") {
            inside = true;
            out.push(line);
        } else if inside && !t.is_empty() && line.starts_with([' ', '\t']) {
            out.push(line);
        } else {
            inside = false;
        }
    }
    if out.is_empty() { reply.trim().to_owned() } else { out.join("\n") }
}

/// Checks out the best program at work_dir/best and runs the manifest's on_best command there.
pub fn run_on_best(cfg: &Config, p: &Program) -> Result<()> {
    let dir = cfg.work_dir.join("best");
    if dir.exists() {
        let _ = crate::util::git(&cfg.repo, &["worktree", "remove", "--force", &dir.to_string_lossy()]);
        let _ = fs::remove_dir_all(&dir);
    }
    crate::util::git(&cfg.repo, &["worktree", "add", "--detach", &dir.to_string_lossy(), &p.commit])?;
    let fill = |a: &String| {
        a.replace("{dir}", &dir.to_string_lossy())
            .replace("{id}", &p.id.to_string())
            .replace("{score}", &format!("{}", p.eval.score))
            .replace("{commit}", &p.commit)
            .replace("{work_dir}", &cfg.work_dir.to_string_lossy())
    };
    let argv: Vec<String> = cfg.on_best.iter().map(fill).collect();
    let out =
        std::process::Command::new(&argv[0]).args(&argv[1..]).current_dir(&cfg.harness).envs(cfg.env.iter().map(|(k, v)| (k.clone(), fill(v)))).output()?;
    if !out.status.success() {
        return Err(format!("{:?} exited with {}: {}", argv, out.status, String::from_utf8_lossy(&out.stderr)).into());
    }
    Ok(())
}
