//! The target manifest (`nanoevolve.json`) and how it resolves.
//!
//! nanoevolve holds no targets. A target is a directory anywhere, usually inside the repository it
//! optimizes, holding nanoevolve.json, a task file and an evaluator. Relative paths in the manifest
//! resolve against that directory. On first use the directory is copied into the run's work dir
//! (harness/), and every evaluation runs from that copy: mutation agents edit worktrees, never the
//! harness, and the copy is hashed so a change to it during a wave is caught.

use crate::{Result, guard, json::{FromJson, ObjReader, Value}, prefs, rotation, swarm, util::git};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

/// The agent command used when the manifest names none: nanocode's headless mode. The prompt arrives
/// on stdin and the reply on stdout. An argument that is exactly a placeholder which resolves to an
/// empty string is dropped, along with the flag before it.
pub const DEFAULT_AGENT: &[&str] = &["nanocode", "exec", "--harness", "{harness}", "--model", "{model}", "--thinking", "{thinking}"];

#[derive(Clone, Debug)]
pub struct ModelChoice {
    pub model: String,
    pub harness: String,
    pub thinking: String,
    pub weight: f64,
    /// Most this model may spend (as its agents report it) before it stops being picked.
    pub budget_usd: Option<f64>,
    pub timeout_min: Option<u64>,
}

impl ModelChoice {
    pub fn new(model: &str, harness: &str, thinking: &str) -> Self {
        ModelChoice { model: model.into(), harness: harness.into(), thinking: thinking.into(), weight: 1.0, budget_usd: None, timeout_min: None }
    }
    pub fn label(&self) -> String {
        let m = if !self.model.is_empty() {
            self.model.as_str()
        } else if !self.harness.is_empty() {
            self.harness.as_str()
        } else {
            "default"
        };
        format!("{m}/{}", self.thinking)
    }
}

impl FromJson for ModelChoice {
    fn from_json(v: &Value) -> Result<Self> {
        let mut r = ObjReader::new(v, "model_choice")?;
        let m = ModelChoice {
            model: r.opt_or("model", String::new())?,
            harness: r.opt_or("harness", String::new())?,
            thinking: r.opt_or("thinking", "high".into())?,
            weight: r.opt_or("weight", 1.0)?,
            budget_usd: r.opt("budget_usd")?,
            timeout_min: r.opt("timeout_min")?,
        };
        r.deny_unknown()?;
        Ok(m)
    }
}

/// A feature dimension for MAP-Elites grid.
#[derive(Clone, Debug)]
pub struct Feature {
    pub metric: String,
    pub bins: Vec<f64>,
}

impl FromJson for Feature {
    fn from_json(v: &Value) -> Result<Self> {
        let mut r = ObjReader::new(v, "feature")?;
        let f = Feature {
            metric: r.req("metric")?,
            bins: r.req("bins")?,
        };
        Ok(f)
    }
}

/// A would-be new best is re-measured before it counts (see the README's accuracy section).
#[derive(Clone, Debug)]
pub struct AccuracyConfig {
    pub confirm_runs: usize,
    /// eval, or holdout for evaluators that support fresh inputs salted with NE_SEED_SALT.
    pub confirm_mode: String,
    /// lcb (mean - z * standard error), median, mean or min of the fresh runs.
    pub select: String,
    pub z: f64,
    pub min_gain_pct: f64,
    pub confirm_max_runs: usize,
}

impl Default for AccuracyConfig {
    fn default() -> Self {
        AccuracyConfig {
            confirm_runs: 2,
            confirm_mode: "eval".into(),
            select: "lcb".into(),
            z: 1.0,
            min_gain_pct: 0.5,
            confirm_max_runs: 8,
        }
    }
}

impl FromJson for AccuracyConfig {
    fn from_json(v: &Value) -> Result<Self> {
        let mut r = ObjReader::new(v, "accuracy")?;
        let a = AccuracyConfig {
            confirm_runs: r.opt_or("confirm_runs", 2)?,
            confirm_mode: r.opt_or("confirm_mode", "eval".into())?,
            select: r.opt_or("select", "lcb".into())?,
            z: r.opt_or("z", 1.0)?,
            min_gain_pct: r.opt_or("min_gain_pct", 0.5)?,
            confirm_max_runs: r.opt_or("confirm_max_runs", 8)?,
        };
        r.deny_unknown()?;
        Ok(a)
    }
}

#[derive(Clone, Debug)]
pub struct InsightsConfig {
    /// Refresh the lessons every this many programs.
    pub every: usize,
    pub model: String,
    pub harness: String,
    pub thinking: String,
}

impl FromJson for InsightsConfig {
    fn from_json(v: &Value) -> Result<Self> {
        let mut r = ObjReader::new(v, "insights")?;
        let c = InsightsConfig {
            every: r.opt_or("every", 10)?,
            model: r.opt_or("model", String::new())?,
            harness: r.opt_or("harness", String::new())?,
            thinking: r.opt_or("thinking", "high".into())?,
        };
        r.deny_unknown()?;
        Ok(c)
    }
}

/// What nanoevolve.json holds. Only editable, evaluator and task are required.
#[derive(Clone, Debug)]
pub struct Manifest {
    /// Short name, used for the default work dir, reports and surveys.
    pub name: String,
    /// The repository to evolve. Defaults to the git repository that holds the manifest.
    pub repo: Option<PathBuf>,
    /// The commit, branch or tag the search starts from; pinned to a commit on first use. Default HEAD.
    pub base: String,
    /// Path prefixes, relative to the repository root, that agents may change.
    pub editable: Vec<String>,
    /// The evaluator command.
    pub evaluator: Vec<String>,
    /// The task file.
    pub task: PathBuf,
    /// Run in each worktree after checkout.
    pub setup: Vec<String>,
    /// The agent's ./ne helper.
    pub helper_script: Option<PathBuf>,
    /// Where runs keep their state.
    pub work_dir: Option<PathBuf>,
    /// The agent command.
    pub agent: Vec<String>,
    pub models: Vec<ModelChoice>,
    pub workers: usize,
    pub islands: usize,
    pub max_programs: usize,
    /// Spending cap; 0 = none.
    pub budget_usd: f64,
    pub agent_timeout_min: u64,
    /// The first this many programs start from the baseline without inspirations.
    pub seed_independent: usize,
    pub migrate_every: usize,
    /// One focus line per island.
    pub focus: Vec<String>,
    pub rng_seed: u64,
    /// Run whenever a program becomes the best.
    pub on_best: Vec<String>,
    /// Environment for the agent, helper, setup and evaluator.
    pub env: BTreeMap<String, String>,
    pub score_label: String,
    pub helper: String,
    pub final_message: String,
    pub features: Vec<Feature>,
    pub preferences: Option<prefs::PrefConfig>,
    pub rotation: Option<rotation::RotationConfig>,
    pub web_search: bool,
    pub guard: guard::GuardConfig,
    pub accuracy: AccuracyConfig,
    pub swarm: Option<swarm::SwarmConfig>,
    /// Parent selection: map_elites or weighted.
    pub selection: String,
    pub selection_lambda: f64,
    /// Model selection: weights or thompson.
    pub model_selection: String,
    pub island_reset_every: usize,
    pub cascade: Vec<String>,
    pub dedupe: bool,
    pub insights: Option<InsightsConfig>,
}

impl FromJson for Manifest {
    fn from_json(v: &Value) -> Result<Self> {
        let mut r = ObjReader::new(v, "manifest")?;
        let m = Manifest {
            name: r.opt_or("name", String::new())?,
            repo: r.opt("repo")?,
            base: r.opt_or("base", "HEAD".into())?,
            editable: r.req("editable")?,
            evaluator: r.req("evaluator")?,
            task: r.req("task")?,
            setup: r.opt_or("setup", Vec::new())?,
            helper_script: r.opt("helper_script")?,
            work_dir: r.opt("work_dir")?,
            agent: r.opt_or("agent", Vec::new())?,
            models: r.opt_or("models", vec![ModelChoice::new("", "", "high")])?,
            workers: r.opt_or("workers", 2)?,
            islands: r.opt_or("islands", 2)?,
            max_programs: r.opt_or("max_programs", 20)?,
            budget_usd: r.opt_or("budget_usd", 0.0)?,
            agent_timeout_min: r.opt_or("agent_timeout_min", 45)?,
            seed_independent: r.opt_or("seed_independent", 0)?,
            migrate_every: r.opt_or("migrate_every", 8)?,
            focus: r.opt_or("focus", Vec::new())?,
            rng_seed: r.opt_or("rng_seed", 1u64)?,
            on_best: r.opt_or("on_best", Vec::new())?,
            env: r.opt_or("env", BTreeMap::new())?,
            score_label: r.opt_or("score_label", "score".into())?,
            helper: r.opt_or("helper", "Run ./ne quick as often as you like: it runs the evaluator's quick mode on your worktree and prints its report. ./ne check runs only the correctness gates. ".into())?,
            final_message: r.opt_or("final_message", "what you changed, why it should score better, and what ./ne quick showed".into())?,
            features: r.opt_or("features", Vec::new())?,
            preferences: r.opt("preferences")?,
            rotation: r.opt("rotation")?,
            web_search: r.opt_or("web_search", true)?,
            guard: r.opt_or("guard", guard::GuardConfig::default())?,
            accuracy: r.opt_or("accuracy", AccuracyConfig::default())?,
            swarm: r.opt("swarm")?,
            selection: r.opt_or("selection", "map_elites".into())?,
            selection_lambda: r.opt_or("selection_lambda", 2.0)?,
            model_selection: r.opt_or("model_selection", "weights".into())?,
            island_reset_every: r.opt_or("island_reset_every", 0)?,
            cascade: r.opt_or("cascade", Vec::new())?,
            dedupe: r.opt_or("dedupe", true)?,
            insights: r.opt("insights")?,
        };
        r.deny_unknown()?;
        Ok(m)
    }
}

/// A manifest resolved against the filesystem: absolute paths, a pinned base commit, and the harness
/// copy every evaluation runs from.
#[derive(Clone, Debug)]
pub struct Config {
    pub m: Manifest,
    pub name: String,
    pub repo: PathBuf,
    pub base: String,
    pub work_dir: PathBuf,
    /// The target directory the manifest lives in (the source of the harness copy).
    pub source: PathBuf,
    /// work_dir/harness: the copy evaluations run from.
    pub harness: PathBuf,
    pub task_file: PathBuf,
    pub helper_script: Option<PathBuf>,
    pub agent: Vec<String>,
}

impl std::ops::Deref for Config {
    type Target = Manifest;
    fn deref(&self) -> &Manifest {
        &self.m
    }
}

fn default_home() -> PathBuf {
    if let Some(h) = std::env::var_os("NANOEVOLVE_HOME") {
        return PathBuf::from(h);
    }
    if let Some(s) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(s).join("nanoevolve");
    }
    PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| ".".into())).join(".local/state/nanoevolve")
}

fn absolute(p: &Path) -> Result<PathBuf> {
    Ok(if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir()?.join(p) })
}

impl Config {
    /// Reads a manifest (a nanoevolve.json, or the directory holding one) and resolves it.
    pub fn load(path: &Path) -> Result<Self> {
        let path = absolute(path)?;
        let file = if path.is_dir() { path.join("nanoevolve.json") } else { path };
        let text = fs::read_to_string(&file).map_err(|e| format!("reading {}: {e}", file.display()))?;
        let m: Manifest = crate::json::from_str::<Manifest>(&text).map_err(|e| format!("{}: {e}", file.display()))?;
        let source = file.parent().ok_or("manifest has no directory")?.canonicalize()?;
        let name = if m.name.is_empty() { source.file_name().and_then(|s| s.to_str()).unwrap_or("target").to_owned() } else { m.name.clone() };
        if name.is_empty() || name.contains('/') || name.starts_with('.') {
            return Err(format!("target name {name:?} must be a plain directory name").into());
        }
        let repo = match &m.repo {
            Some(r) => source.join(r).canonicalize()?,
            None => {
                PathBuf::from(git(&source, &["rev-parse", "--show-toplevel"]).map_err(|_| "the manifest is not inside a git repository; set \"repo\"")?.trim())
            }
        };
        let work_dir = match &m.work_dir {
            Some(w) => source.join(w),
            None => default_home().join(&name),
        };
        if m.evaluator.is_empty() || m.editable.is_empty() {
            return Err("the manifest needs a non-empty evaluator and editable list".into());
        }
        if m.models.is_empty() || m.workers == 0 || m.islands == 0 {
            return Err("models, workers and islands must not be empty or zero".into());
        }
        fs::create_dir_all(&work_dir)?;
        let work_dir = work_dir.canonicalize()?;
        if work_dir.starts_with(&repo) {
            return Err(format!("work_dir {} is inside the repository being evolved; put it outside", work_dir.display()).into());
        }
        let base = pin_base(&repo, &work_dir, &m.base)?;
        let harness = work_dir.join("harness");
        if !harness.exists() {
            copy_harness(&source, &harness)?;
        }
        let task_file = harness.join(&m.task);
        let helper_script = m.helper_script.as_ref().map(|h| harness.join(h));
        let agent = if m.agent.is_empty() { DEFAULT_AGENT.iter().map(|s| s.to_string()).collect() } else { m.agent.clone() };
        Ok(Config { name, repo, base, work_dir, source, harness, task_file, helper_script, agent, m })
    }

    /// The target directory's path inside the repository, when it lives there.
    pub fn harness_in_repo(&self) -> Option<String> {
        let rel = self.source.strip_prefix(&self.repo).ok()?;
        let s = rel.to_string_lossy().into_owned();
        (!s.is_empty()).then(|| s + "/")
    }

    pub fn programs_path(&self) -> PathBuf {
        self.work_dir.join("programs.jsonl")
    }

    /// Environment for one slot's agent, helper, setup and evaluator.
    pub fn env_for(&self, slot: usize) -> Vec<(String, String)> {
        let scratch = self.scratch_dir(slot);
        let sub = |v: &str| {
            v.replace("{scratch}", &scratch.display().to_string())
                .replace("{slot}", &slot.to_string())
                .replace("{work_dir}", &self.work_dir.display().to_string())
        };
        let mut v = vec![
            ("NE_SLOT".to_owned(), slot.to_string()),
            ("NE_WORK_DIR".to_owned(), self.work_dir.display().to_string()),
            ("NE_SCRATCH".to_owned(), scratch.display().to_string()),
            ("NE_HARNESS".to_owned(), self.harness.display().to_string()),
        ];
        v.extend(self.m.env.iter().map(|(k, x)| (k.clone(), sub(x))));
        v
    }

    pub fn slot_dir(&self, slot: usize) -> PathBuf {
        self.work_dir.join("slots").join(slot.to_string())
    }
    pub fn scratch_dir(&self, slot: usize) -> PathBuf {
        self.work_dir.join("scratch").join(slot.to_string())
    }
}

/// Resolves the base to a commit once and keeps it in work_dir/base.
fn pin_base(repo: &Path, work_dir: &Path, base: &str) -> Result<String> {
    let pinned = work_dir.join("base");
    if let Ok(s) = fs::read_to_string(&pinned) {
        return Ok(s.trim().to_owned());
    }
    let sha = git(repo, &["rev-parse", "--verify", &format!("{base}^{{commit}}")])?.trim().to_owned();
    fs::write(&pinned, &sha)?;
    Ok(sha)
}

/// Copies the target directory into the run's harness dir, skipping version-control metadata.
pub fn copy_harness(from: &Path, to: &Path) -> Result<()> {
    let tmp = to.with_extension("tmp");
    let _ = fs::remove_dir_all(&tmp);
    copy_dir(from, &tmp)?;
    if to.exists() {
        fs::remove_dir_all(to)?;
    }
    fs::rename(&tmp, to)?;
    Ok(())
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for e in fs::read_dir(from)? {
        let e = e?;
        let name = e.file_name();
        if name == ".git" {
            continue;
        }
        let (src, dst) = (e.path(), to.join(&name));
        let ty = e.file_type()?;
        if ty.is_dir() {
            copy_dir(&src, &dst)?;
        } else if ty.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&src)?, &dst)?;
        } else {
            fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}
