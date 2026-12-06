//! The target manifest (`nanoevolve.json`) and how it resolves.
//!
//! nanoevolve holds no targets. A target is a directory anywhere, usually inside the repository it
//! optimizes, holding nanoevolve.json, a task file and an evaluator. Relative paths in the manifest
//! resolve against that directory. On first use the directory is copied into the run's work dir
//! (harness/), and every evaluation runs from that copy: mutation agents edit worktrees, never the
//! harness, and the copy is hashed so a change to it during a wave is caught.

use crate::{Result, guard, prefs, rotation, swarm, util::git};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

/// The agent command used when the manifest names none: nanocode's headless mode. The prompt arrives
/// on stdin and the reply on stdout. An argument that is exactly a placeholder which resolves to an
/// empty string is dropped, along with the flag before it.
pub const DEFAULT_AGENT: &[&str] = &["nanocode", "exec", "--harness", "{harness}", "--model", "{model}", "--thinking", "{thinking}"];

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct ModelChoice {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub harness: String,
    #[serde(default = "d_thinking")]
    pub thinking: String,
    #[serde(default = "d_weight")]
    pub weight: f64,
    /// Most this model may spend (as its agents report it) before it stops being picked.
    #[serde(default)]
    pub budget_usd: Option<f64>,
    #[serde(default)]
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

fn d_thinking() -> String {
    "high".into()
}
fn d_weight() -> f64 {
    1.0
}

/// What nanoevolve.json holds. Only editable, evaluator and task are required.
#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Short name, used for the default work dir, reports and surveys. Defaults to the directory name.
    #[serde(default)]
    pub name: String,
    /// The repository to evolve. Defaults to the git repository that holds the manifest.
    #[serde(default)]
    pub repo: Option<PathBuf>,
    /// The commit, branch or tag the search starts from; pinned to a commit on first use. Default HEAD.
    #[serde(default = "d_base")]
    pub base: String,
    /// Path prefixes, relative to the repository root, that agents may change. Everything else is reverted.
    pub editable: Vec<String>,
    /// The evaluator command, run from the harness copy: <evaluator...> <mode> <worktree> <scratch> <out.json>.
    pub evaluator: Vec<String>,
    /// The task file: the goal, the rules, and how it is scored.
    pub task: PathBuf,
    /// Run in each worktree after checkout, from the harness copy, with the worktree and scratch dir appended.
    #[serde(default)]
    pub setup: Vec<String>,
    /// The agent's ./ne helper. Default: a generated script that runs the evaluator in quick or check mode.
    #[serde(default)]
    pub helper_script: Option<PathBuf>,
    /// Where runs keep their state. Default: $NANOEVOLVE_HOME/<name>, else $XDG_STATE_HOME/nanoevolve/<name>,
    /// else ~/.local/state/nanoevolve/<name>.
    #[serde(default)]
    pub work_dir: Option<PathBuf>,
    /// The agent command. Placeholders: {model} {harness} {thinking} {dir} {prompt_file} {id} {slot}.
    #[serde(default)]
    pub agent: Vec<String>,
    #[serde(default = "d_models")]
    pub models: Vec<ModelChoice>,
    #[serde(default = "d_workers")]
    pub workers: usize,
    #[serde(default = "d_islands")]
    pub islands: usize,
    #[serde(default = "d_max_programs")]
    pub max_programs: usize,
    /// Spending cap over agent sessions (as reported through NE_COST_FILE) and evaluation; 0 = none.
    #[serde(default)]
    pub budget_usd: f64,
    #[serde(default = "d_timeout")]
    pub agent_timeout_min: u64,
    /// The first this many programs start from the baseline without inspirations.
    #[serde(default)]
    pub seed_independent: usize,
    #[serde(default = "d_migrate")]
    pub migrate_every: usize,
    /// One focus line per island.
    #[serde(default)]
    pub focus: Vec<String>,
    #[serde(default = "d_seed")]
    pub rng_seed: u64,
    /// Run whenever a program becomes the best (after confirmation and review), from the harness copy,
    /// on a checkout of its commit at work_dir/best: for promoting it, such as hot-loading it into a
    /// running service. Placeholders: {dir} (the checkout), {id}, {score}, {commit}, {work_dir}.
    #[serde(default)]
    pub on_best: Vec<String>,
    /// Environment for the agent, the helper, setup and the evaluator. Values may use {scratch}, {slot} and {work_dir}.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "d_score_label")]
    pub score_label: String,
    #[serde(default = "d_helper")]
    pub helper: String,
    #[serde(default = "d_final")]
    pub final_message: String,
    #[serde(default)]
    pub features: Vec<Feature>,
    #[serde(default)]
    pub preferences: Option<prefs::PrefConfig>,
    #[serde(default)]
    pub rotation: Option<rotation::RotationConfig>,
    #[serde(default = "yes")]
    pub web_search: bool,
    #[serde(default)]
    pub guard: guard::GuardConfig,
    #[serde(default)]
    pub accuracy: AccuracyConfig,
    #[serde(default)]
    pub swarm: Option<swarm::SwarmConfig>,
    /// Parent selection: map_elites or weighted (see select.rs).
    #[serde(default = "d_selection")]
    pub selection: String,
    /// Selection pressure of the weighted mode: the slope of the sigmoid over score z-scores.
    #[serde(default = "d_lambda")]
    pub selection_lambda: f64,
    /// Model selection: weights or thompson (see select.rs).
    #[serde(default = "d_model_selection")]
    pub model_selection: String,
    /// Every this many programs, the worse half of the islands restart from the best of the others
    /// (FunSearch). 0 = never.
    #[serde(default)]
    pub island_reset_every: usize,
    /// Evaluator modes a candidate must pass, in order, before the full evaluation, such as ["check"]:
    /// broken candidates fail on the cheap gates.
    #[serde(default)]
    pub cascade: Vec<String>,
    /// Skip candidates whose code is identical to a program already evaluated.
    #[serde(default = "yes")]
    pub dedupe: bool,
    /// Periodic lessons: an agent reads the programs so far and writes what works and what does not,
    /// which every later mutation prompt includes.
    #[serde(default)]
    pub insights: Option<InsightsConfig>,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct InsightsConfig {
    /// Refresh the lessons every this many programs.
    #[serde(default = "d_insights_every")]
    pub every: usize,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub harness: String,
    #[serde(default = "d_thinking")]
    pub thinking: String,
}

fn d_insights_every() -> usize {
    10
}
fn d_lambda() -> f64 {
    2.0
}
fn d_selection() -> String {
    "map_elites".into()
}
fn d_model_selection() -> String {
    "weights".into()
}

fn d_base() -> String {
    "HEAD".into()
}
fn d_models() -> Vec<ModelChoice> {
    vec![ModelChoice::new("", "", "high")]
}
fn d_workers() -> usize {
    2
}
fn d_islands() -> usize {
    2
}
fn d_max_programs() -> usize {
    20
}
fn d_timeout() -> u64 {
    45
}
fn d_migrate() -> usize {
    8
}
fn d_seed() -> u64 {
    1
}
fn yes() -> bool {
    true
}
fn d_score_label() -> String {
    "score".into()
}
fn d_helper() -> String {
    "Run ./ne quick as often as you like: it runs the evaluator's quick mode on your worktree and prints its report. ./ne check runs only the correctness gates. ".into()
}
fn d_final() -> String {
    "what you changed, why it should score better, and what ./ne quick showed".into()
}

/// A would-be new best is re-measured before it counts (see the README's accuracy section).
#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct AccuracyConfig {
    #[serde(default = "d_confirm_runs")]
    pub confirm_runs: usize,
    /// eval, or holdout for evaluators that support fresh inputs salted with NE_SEED_SALT.
    #[serde(default = "d_confirm_mode")]
    pub confirm_mode: String,
    /// lcb (mean - z * standard error), median, mean or min of the fresh runs.
    #[serde(default = "d_select")]
    pub select: String,
    #[serde(default = "d_z")]
    pub z: f64,
    #[serde(default = "d_min_gain")]
    pub min_gain_pct: f64,
    #[serde(default = "d_confirm_max")]
    pub confirm_max_runs: usize,
}

fn d_confirm_runs() -> usize {
    2
}
fn d_confirm_mode() -> String {
    "eval".into()
}
fn d_select() -> String {
    "lcb".into()
}
fn d_z() -> f64 {
    1.0
}
fn d_min_gain() -> f64 {
    0.5
}
fn d_confirm_max() -> usize {
    8
}

impl Default for AccuracyConfig {
    fn default() -> Self {
        serde_json::from_str("{}").expect("accuracy defaults")
    }
}

#[derive(Deserialize, Clone, Debug)]
pub struct Feature {
    pub metric: String,
    pub bins: Vec<f64>,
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
    /// Reads a manifest (a nanoevolve.json, or the directory holding one) and resolves it. Pins the
    /// base commit and copies the harness into the work dir on first use.
    pub fn load(path: &Path) -> Result<Self> {
        let path = absolute(path)?;
        let file = if path.is_dir() { path.join("nanoevolve.json") } else { path };
        let text = fs::read_to_string(&file).map_err(|e| format!("reading {}: {e}", file.display()))?;
        let m: Manifest = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", file.display()))?;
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

    /// The target directory's path inside the repository, when it lives there: agents may not change it.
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

/// Resolves the base to a commit once and keeps it in work_dir/base, so a moving branch never shifts
/// a run's baseline.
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
