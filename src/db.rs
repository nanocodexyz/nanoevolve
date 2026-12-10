//! The program database: every evaluated candidate, appended to work_dir/programs.jsonl.

use crate::{
    Result,
    config::Config,
    json::{FromJson, ObjBuilder, ObjReader, ToJson, Value},
    prefs,
    util::lock_file,
};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

/// What the evaluator writes to its out.json.
#[derive(Clone, Default, Debug)]
pub struct Eval {
    pub ok: bool,
    pub stage: String,
    pub score: f64,
    pub scenarios: BTreeMap<String, f64>,
    pub feedback: String,
    pub metrics: BTreeMap<String, f64>,
    pub comparisons: Vec<prefs::Comparison>,
    pub cost_usd: f64,
}

impl ToJson for Eval {
    fn to_json(&self) -> Value {
        ObjBuilder::new()
            .field("ok", &self.ok)
            .field("stage", &self.stage)
            .field("score", &self.score)
            .field("scenarios", &self.scenarios)
            .field("feedback", &self.feedback)
            .field("metrics", &self.metrics)
            .field("comparisons", &self.comparisons)
            .field("cost_usd", &self.cost_usd)
            .build()
    }
}

impl FromJson for Eval {
    fn from_json(v: &Value) -> Result<Self> {
        let mut r = ObjReader::new(v, "eval")?;
        let eval = Eval {
            ok: r.opt_or("ok", false)?,
            stage: r.opt_or("stage", String::new())?,
            score: r.opt_or("score", 0.0)?,
            scenarios: r
                .opt_or_else("scenarios", || {
                    // alias: "speedups"
                    BTreeMap::new()
                })?
                .into_iter()
                .collect(),
            feedback: r.opt_or("feedback", String::new())?,
            metrics: r.opt_or("metrics", BTreeMap::new())?,
            comparisons: r.opt_or("comparisons", Vec::new())?,
            cost_usd: r.opt_or("cost_usd", 0.0)?,
        };
        // Handle "speedups" alias for scenarios
        let _ = r.opt_raw("speedups"); // mark as seen to avoid unknown field errors
        Ok(eval)
    }
}

impl Eval {
    pub fn failed(stage: &str, feedback: impl Into<String>) -> Self {
        Eval { stage: stage.into(), feedback: feedback.into(), ..Default::default() }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Program {
    pub id: usize,
    pub parent: Option<usize>,
    pub island: usize,
    pub inspirations: Vec<usize>,
    pub kind: String,
    pub model: String,
    pub focus: String,
    pub commit: String,
    pub idea: String,
    pub files: Vec<String>,
    pub lines_changed: usize,
    pub eval: Eval,
    pub cost_usd: f64,
    pub agent_secs: f64,
    pub eval_secs: f64,
    pub timed_out: bool,
    pub finished_unix: u64,
    pub optimizer: String,
}

impl ToJson for Program {
    fn to_json(&self) -> Value {
        ObjBuilder::new()
            .field("id", &self.id)
            .field("parent", &self.parent)
            .field("island", &self.island)
            .field("inspirations", &self.inspirations)
            .field("kind", &self.kind)
            .field("model", &self.model)
            .field("focus", &self.focus)
            .field("commit", &self.commit)
            .field("idea", &self.idea)
            .field("files", &self.files)
            .field("lines_changed", &self.lines_changed)
            .field("eval", &self.eval)
            .field("cost_usd", &self.cost_usd)
            .field("agent_secs", &self.agent_secs)
            .field("eval_secs", &self.eval_secs)
            .field("timed_out", &self.timed_out)
            .field("finished_unix", &self.finished_unix)
            .field("optimizer", &self.optimizer)
            .build()
    }
}

impl FromJson for Program {
    fn from_json(v: &Value) -> Result<Self> {
        let mut r = ObjReader::new(v, "program")?;
        let p = Program {
            id: r.req("id")?,
            parent: r.opt("parent")?,
            island: r.opt_or("island", 0)?,
            inspirations: r.opt_or("inspirations", Vec::new())?,
            kind: r.opt_or("kind", String::new())?,
            model: r.opt_or("model", String::new())?,
            focus: r.opt_or("focus", String::new())?,
            commit: r.opt_or("commit", String::new())?,
            idea: r.opt_or("idea", String::new())?,
            files: r.opt_or("files", Vec::new())?,
            lines_changed: r.opt_or("lines_changed", 0)?,
            eval: r.opt_or_else("eval", Eval::default)?,
            cost_usd: r.opt_or("cost_usd", 0.0)?,
            agent_secs: r.opt_or("agent_secs", 0.0)?,
            eval_secs: r.opt_or("eval_secs", 0.0)?,
            timed_out: r.opt_or("timed_out", false)?,
            finished_unix: r.opt_or("finished_unix", 0)?,
            optimizer: r.opt_or("optimizer", String::new())?,
        };
        Ok(p)
    }
}

/// Whether a program counts: it passed every gate and the reviewer did not quarantine it.
pub fn counts(p: &Program) -> bool {
    p.eval.ok && p.eval.metrics.get("audit").copied().unwrap_or(0.0) < 1.0
}

/// The program's MAP-Elites cell.
pub fn features(cfg: &Config, p: &Program) -> Vec<String> {
    if cfg.features.is_empty() {
        let best = p.eval.scenarios.iter().max_by(|a, b| a.1.total_cmp(b.1)).map(|(k, _)| k.clone()).unwrap_or_default();
        let size = match p.lines_changed {
            0..=40 => 0,
            41..=150 => 1,
            151..=500 => 2,
            _ => 3,
        };
        return vec![best, size.to_string()];
    }
    cfg.features
        .iter()
        .map(|f| {
            let v = if f.metric == "lines_changed" { p.lines_changed as f64 } else { p.eval.metrics.get(&f.metric).copied().unwrap_or(f64::NAN) };
            if v.is_nan() { "-".to_owned() } else { f.bins.iter().filter(|b| v > **b).count().to_string() }
        })
        .collect()
}

pub struct Db {
    pub path: PathBuf,
    pub programs: Vec<Program>,
    pub migrated: Vec<Vec<usize>>,
    pub resets: Vec<usize>,
}

impl Db {
    pub fn load(path: PathBuf, islands: usize) -> Result<Self> {
        let programs = match fs::read_to_string(&path) {
            Ok(s) => {
                let mut v = Vec::new();
                for line in s.lines() {
                    if !line.trim().is_empty() {
                        v.push(crate::json::from_str::<Program>(line).map_err(|e| format!("parsing program in {}: {e}", path.display()))?);
                    }
                }
                v
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self { path, programs, migrated: vec![Vec::new(); islands.max(1)], resets: vec![0; islands.max(1)] })
    }

    pub fn open(cfg: &Config) -> Result<Self> {
        let mut db = Db::load(cfg.programs_path(), cfg.islands)?;
        if let Some(r) = prefs::load_ratings(&cfg.work_dir) {
            db.apply_ratings(&r);
        }
        Ok(db)
    }

    pub fn work_dir(&self) -> PathBuf {
        self.path.parent().map(Path::to_path_buf).unwrap_or_default()
    }

    pub fn push(&mut self, p: Program) -> Result<()> {
        let _lock = lock_file(&self.path.with_extension("lock"))?;
        let mut f = fs::OpenOptions::new().create(true).append(true).open(&self.path)?;
        writeln!(f, "{}", crate::json::to_json_string(&p))?;
        self.programs.push(p);
        Ok(())
    }

    pub fn get(&self, id: usize) -> Option<&Program> {
        self.programs.iter().find(|p| p.id == id)
    }

    pub fn ok(&self) -> impl Iterator<Item = &Program> {
        self.programs.iter().filter(|p| counts(p))
    }

    pub fn best(&self) -> &Program {
        self.ok()
            .fold(None::<&Program>, |b, p| match b {
                Some(b) if p.eval.score <= b.eval.score => Some(b),
                _ => Some(p),
            })
            .unwrap_or(&self.programs[0])
    }

    pub fn best_except(&self, id: usize) -> f64 {
        self.ok().filter(|p| p.id != id).map(|p| p.eval.score).fold(f64::NEG_INFINITY, f64::max)
    }

    pub fn island_pool(&self, island: usize) -> Vec<&Program> {
        let floor = self.resets.get(island).copied().unwrap_or(0);
        let mut v: Vec<&Program> = self.ok().filter(|p| p.island == island && p.id != 0 && p.id > floor).collect();
        for id in self.migrated.get(island).into_iter().flatten() {
            if let Some(p) = self.programs.iter().find(|p| p.id == *id && counts(p))
                && !v.iter().any(|q| q.id == p.id)
            {
                v.push(p);
            }
        }
        v
    }

    pub fn elites(&self, cfg: &Config, island: usize) -> Vec<&Program> {
        let mut grid: BTreeMap<Vec<String>, &Program> = BTreeMap::new();
        for p in self.island_pool(island) {
            let k = features(cfg, p);
            if grid.get(&k).is_none_or(|q| p.eval.score > q.eval.score) {
                grid.insert(k, p);
            }
        }
        grid.into_values().collect()
    }

    pub fn migrate(&mut self, islands: usize) {
        for i in 0..islands {
            let best = self.island_pool(i).into_iter().max_by(|a, b| a.eval.score.total_cmp(&b.eval.score)).map(|p| p.id);
            if let Some(b) = best {
                let to = (i + 1) % islands;
                if !self.migrated[to].contains(&b) {
                    self.migrated[to].push(b);
                }
            }
        }
    }

    pub fn reset_islands(&mut self, islands: usize, rng: &mut crate::util::Rng) -> Vec<usize> {
        if islands < 2 {
            return vec![];
        }
        let best_of = |db: &Db, i: usize| db.island_pool(i).into_iter().max_by(|a, b| a.eval.score.total_cmp(&b.eval.score)).map(|p| (p.id, p.eval.score));
        let mut ranked: Vec<(usize, f64)> = (0..islands).map(|i| (i, best_of(self, i).map_or(f64::NEG_INFINITY, |b| b.1))).collect();
        ranked.sort_by(|a, b| a.1.total_cmp(&b.1));
        let (worse, better) = ranked.split_at(islands / 2);
        let max_id = self.programs.iter().map(|p| p.id).max().unwrap_or(0);
        let mut reset = Vec::new();
        for &(i, _) in worse {
            let donor = better[rng.below(better.len())].0;
            let Some((seed, _)) = best_of(self, donor) else { continue };
            self.resets[i] = max_id;
            self.migrated[i] = vec![seed];
            reset.push(i);
        }
        reset
    }

    pub fn spent(&self) -> f64 {
        self.programs.iter().map(|p| p.cost_usd).sum::<f64>() + self.eval_spent()
    }

    pub fn eval_spent(&self) -> f64 {
        match fs::read_to_string(self.work_dir().join("eval_costs.jsonl")) {
            Ok(s) => s.lines().filter_map(|l| crate::json::parse(l).ok()).filter_map(|v| v.get("usd").and_then(|x| x.as_f64())).sum(),
            Err(_) => self.programs.iter().map(|p| p.eval.cost_usd).sum(),
        }
    }

    pub fn spent_on(&self, label: &str) -> f64 {
        self.programs.iter().filter(|p| p.model == label).map(|p| p.cost_usd).sum()
    }

    pub fn apply_ratings(&mut self, r: &prefs::Ratings) {
        for p in self.programs.iter_mut() {
            if let Some(x) = r.programs.get(&p.id)
                && p.eval.ok
            {
                p.eval.score = x.rating;
                p.eval.metrics.insert("rating".into(), x.rating);
                if x.judge_vs_base >= 0.0 {
                    p.eval.metrics.insert("judge_vs_base".into(), x.judge_vs_base);
                }
                if x.human_rating >= 0.0 {
                    p.eval.metrics.insert("human_rating".into(), x.human_rating);
                }
                p.eval.metrics.insert("human_labels".into(), x.human_labels as f64);
            }
        }
    }

    pub fn ok_ids(&self) -> Vec<usize> {
        self.ok().map(|p| p.id).collect()
    }

    pub fn pareto(&self) -> Vec<&Program> {
        let ok: Vec<&Program> = self.ok().filter(|p| p.id != 0).collect();
        ok.iter()
            .filter(|p| {
                !ok.iter().any(|q| {
                    q.id != p.id
                        && p.eval.scenarios.iter().all(|(k, v)| q.eval.scenarios.get(k).is_some_and(|w| w >= v))
                        && p.eval.scenarios.iter().any(|(k, v)| q.eval.scenarios.get(k).is_some_and(|w| w > v))
                })
            })
            .copied()
            .collect()
    }

    pub fn rewrite(&mut self, cfg: &Config, p: &Program) -> Result<()> {
        let prog_dir = cfg.work_dir.join("programs").join(p.id.to_string());
        fs::create_dir_all(&prog_dir)?;
        fs::write(prog_dir.join("program.json"), crate::json::to_json_string_pretty(p))?;
        for q in self.programs.iter_mut() {
            if q.id == p.id {
                *q = p.clone();
            }
        }
        let _lock = lock_file(&self.path.with_extension("lock"))?;
        let raw = Db::load(self.path.clone(), cfg.islands)?;
        let mut body = String::new();
        for q in &raw.programs {
            let prog = if q.id == p.id { p } else { q };
            body.push_str(&crate::json::to_json_string(prog));
            body.push('\n');
        }
        let tmp = self.path.with_extension("tmp");
        fs::write(&tmp, body)?;
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}
