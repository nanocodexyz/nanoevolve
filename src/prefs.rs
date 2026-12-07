//! Preference fitness for quality targets: pairwise comparisons from an LLM judge and from people,
//! a Bradley-Terry fit over both, and surveys that ask people about the pairs whose outcome is most
//! uncertain and most decision-relevant.
//!
//! Files under work_dir (all append-only JSONL except ratings.json and the survey folders):
//! - comparisons.jsonl: judge verdicts the evaluator returned ({a, b, item, p_a, source, reason}).
//! - preferences.jsonl: human labels ingested from answered surveys ({a, b, item, winner, rater, ...}).
//! - ratings.json: the latest fit, which the orchestrator reads as each program's score.
//! - surveys/pending/<id>.json, surveys/answered/<id>.json, surveys/done/<id>.json.

use crate::json::{FromJson, ObjBuilder, ObjReader, ToJson, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone, Debug)]
pub struct PrefConfig {
    pub every: usize,
    pub per_round: usize,
    pub max_pending: usize,
    pub top: usize,
    pub audience: Vec<String>,
    pub question: String,
    pub context: String,
    pub expires_hours: u64,
    pub human_weight: f64,
    pub judge_prior_agree: f64,
    pub judge_prior_n: f64,
}

impl Default for PrefConfig {
    fn default() -> Self {
        PrefConfig {
            every: 3,
            per_round: 3,
            max_pending: 9,
            top: 3,
            audience: Vec::new(),
            question: "Which answer would you rather see for: {item}".into(),
            context: String::new(),
            expires_hours: 48,
            human_weight: 3.0,
            judge_prior_agree: 0.75,
            judge_prior_n: 4.0,
        }
    }
}

impl FromJson for PrefConfig {
    fn from_json(v: &Value) -> crate::Result<Self> {
        let mut r = ObjReader::new(v, "pref_config")?;
        let cfg = PrefConfig {
            every: r.opt_or("every", 3)?,
            per_round: r.opt_or("per_round", 3)?,
            max_pending: r.opt_or("max_pending", 9)?,
            top: r.opt_or("top", 3)?,
            audience: r.opt_or("audience", Vec::new())?,
            question: r.opt_or("question", "Which answer would you rather see for: {item}".into())?,
            context: r.opt_or("context", String::new())?,
            expires_hours: r.opt_or("expires_hours", 48u64)?,
            human_weight: r.opt_or("human_weight", 3.0)?,
            judge_prior_agree: r.opt_or("judge_prior_agree", 0.75)?,
            judge_prior_n: r.opt_or("judge_prior_n", 4.0)?,
        };
        Ok(cfg)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Comparison {
    pub a: usize,
    pub b: usize,
    pub item: String,
    pub p_a: f64,
    pub source: String,
    pub model: String,
    pub reason: String,
}

impl ToJson for Comparison {
    fn to_json(&self) -> Value {
        ObjBuilder::new()
            .field("a", &self.a)
            .field("b", &self.b)
            .field("item", &self.item)
            .field("p_a", &self.p_a)
            .field("source", &self.source)
            .field("model", &self.model)
            .field("reason", &self.reason)
            .build()
    }
}

impl FromJson for Comparison {
    fn from_json(v: &Value) -> crate::Result<Self> {
        let mut r = ObjReader::new(v, "comparison")?;
        let c = Comparison {
            a: r.req("a")?,
            b: r.req("b")?,
            item: r.req("item")?,
            p_a: r.req("p_a")?,
            source: r.opt_or("source", String::new())?,
            model: r.opt_or("model", String::new())?,
            reason: r.opt_or("reason", String::new())?,
        };
        Ok(c)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Preference {
    pub a: usize,
    pub b: usize,
    pub item: String,
    pub winner: String,
    pub rater: String,
    pub survey: String,
    pub comment: String,
    pub unix: u64,
}

impl ToJson for Preference {
    fn to_json(&self) -> Value {
        ObjBuilder::new()
            .field("a", &self.a)
            .field("b", &self.b)
            .field("item", &self.item)
            .field("winner", &self.winner)
            .field("rater", &self.rater)
            .field("survey", &self.survey)
            .field("comment", &self.comment)
            .field("unix", &self.unix)
            .build()
    }
}

impl FromJson for Preference {
    fn from_json(v: &Value) -> crate::Result<Self> {
        let mut r = ObjReader::new(v, "preference")?;
        let p = Preference {
            a: r.req("a")?,
            b: r.req("b")?,
            item: r.req("item")?,
            winner: r.req("winner")?,
            rater: r.opt_or("rater", String::new())?,
            survey: r.opt_or("survey", String::new())?,
            comment: r.opt_or("comment", String::new())?,
            unix: r.opt_or("unix", 0u64)?,
        };
        Ok(p)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Rating {
    pub rating: f64,
    pub judge_vs_base: f64,
    pub human_rating: f64,
    pub human_labels: usize,
    pub judge_items: usize,
}

impl ToJson for Rating {
    fn to_json(&self) -> Value {
        ObjBuilder::new()
            .field("rating", &self.rating)
            .field("judge_vs_base", &self.judge_vs_base)
            .field("human_rating", &self.human_rating)
            .field("human_labels", &self.human_labels)
            .field("judge_items", &self.judge_items)
            .build()
    }
}

impl FromJson for Rating {
    fn from_json(v: &Value) -> crate::Result<Self> {
        let mut r = ObjReader::new(v, "rating")?;
        let rt = Rating {
            rating: r.opt_or("rating", 0.5)?,
            judge_vs_base: r.opt_or("judge_vs_base", -1.0)?,
            human_rating: r.opt_or("human_rating", -1.0)?,
            human_labels: r.opt_or("human_labels", 0)?,
            judge_items: r.opt_or("judge_items", 0)?,
        };
        Ok(rt)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Agreement {
    pub labeled: usize,
    pub agree: f64,
    pub alpha: f64,
    pub judge_weight: f64,
}

impl ToJson for Agreement {
    fn to_json(&self) -> Value {
        ObjBuilder::new()
            .field("labeled", &self.labeled)
            .field("agree", &self.agree)
            .field("alpha", &self.alpha)
            .field("judge_weight", &self.judge_weight)
            .build()
    }
}

impl FromJson for Agreement {
    fn from_json(v: &Value) -> crate::Result<Self> {
        let mut r = ObjReader::new(v, "agreement")?;
        let a = Agreement {
            labeled: r.opt_or("labeled", 0)?,
            agree: r.opt_or("agree", 0.0)?,
            alpha: r.opt_or("alpha", 0.0)?,
            judge_weight: r.opt_or("judge_weight", 0.0)?,
        };
        Ok(a)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Ratings {
    pub agreement: Agreement,
    pub programs: BTreeMap<usize, Rating>,
}

impl ToJson for Ratings {
    fn to_json(&self) -> Value {
        ObjBuilder::new()
            .field("agreement", &self.agreement)
            .field("programs", &self.programs)
            .build()
    }
}

impl FromJson for Ratings {
    fn from_json(v: &Value) -> crate::Result<Self> {
        let mut r = ObjReader::new(v, "ratings")?;
        let rt = Ratings {
            agreement: r.opt_or("agreement", Agreement::default())?,
            programs: r.opt_or("programs", BTreeMap::new())?,
        };
        Ok(rt)
    }
}

fn read_jsonl<T: FromJson>(path: &Path) -> Vec<T> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| crate::json::from_str(l).ok())
        .collect()
}

pub fn append_jsonl<T: ToJson>(path: &Path, rows: &[T]) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut f = fs::OpenOptions::new().create(true).append(true).open(path)?;
    for r in rows {
        writeln!(f, "{}", crate::json::to_json_string(r))?;
    }
    Ok(())
}

fn write_atomic(path: &Path, body: &str) -> Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, body)?;
    fs::rename(tmp, path)?;
    Ok(())
}

pub fn judged_against(work: &Path, id: usize) -> Vec<usize> {
    let mut by: Vec<usize> = read_jsonl::<Comparison>(&work.join("comparisons.jsonl"))
        .iter()
        .filter(|c| c.b == id && c.a != id)
        .map(|c| c.a)
        .collect();
    by.sort_unstable();
    by.dedup();
    by
}

pub fn human_data_about(work: &Path, id: usize) -> usize {
    let labels = preferences(work).iter().filter(|p| p.a == id || p.b == id).count();
    let mut surveys = 0;
    for dir in ["surveys/pending", "surveys/answered"] {
        let Ok(rd) = fs::read_dir(work.join(dir)) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(s) = fs::read_to_string(e.path()) else {
                continue;
            };
            let Ok(v) = crate::json::parse(&s) else {
                continue;
            };
            let h = &v["hidden"];
            if h["a_program"].as_u64() == Some(id as u64) || h["b_program"].as_u64() == Some(id as u64) {
                surveys += 1;
            }
        }
    }
    labels + surveys
}

pub fn drop_comparisons(work: &Path, id: usize) -> Result<usize> {
    let path = work.join("comparisons.jsonl");
    let all = read_jsonl::<Comparison>(&path);
    let kept: Vec<&Comparison> = all.iter().filter(|c| c.a != id).collect();
    let dropped = all.len() - kept.len();
    if dropped > 0 {
        let body: String = kept.iter().map(|c| crate::json::to_json_string(*c) + "
").collect();
        write_atomic(&path, &body)?;
    }
    Ok(dropped)
}

pub fn comparisons(work: &Path) -> Vec<Comparison> {
    let mut latest: BTreeMap<(usize, usize, String), Comparison> = BTreeMap::new();
    for c in read_jsonl::<Comparison>(&work.join("comparisons.jsonl")) {
        let (a, b, p) = if c.a <= c.b { (c.a, c.b, c.p_a) } else { (c.b, c.a, 1.0 - c.p_a) };
        latest.insert((a, b, c.item.clone()), Comparison { a, b, p_a: p, ..c });
    }
    latest.into_values().collect()
}

pub fn preferences(work: &Path) -> Vec<Preference> {
    read_jsonl(&work.join("preferences.jsonl"))
}

fn human_p(p: &Preference) -> f64 {
    match p.winner.as_str() {
        "a" => 1.0,
        "b" => 0.0,
        _ => 0.5,
    }
}

fn normalized(a: usize, b: usize, p: f64) -> (usize, usize, f64) {
    if a <= b { (a, b, p) } else { (b, a, 1.0 - p) }
}

fn bradley_terry(ids: &[usize], games: &[(usize, usize, f64, f64)]) -> BTreeMap<usize, f64> {
    let idx: BTreeMap<usize, usize> = ids.iter().enumerate().map(|(i, id)| (*id, i)).collect();
    let n = ids.len();
    let mut w = vec![0.0; n];
    let mut pairs: BTreeMap<(usize, usize), f64> = BTreeMap::new();
    let mut add = |i: usize, j: usize, wins_i: f64, games_ij: f64, w: &mut Vec<f64>| {
        w[i] += wins_i;
        w[j] += games_ij - wins_i;
        *pairs.entry((i.min(j), i.max(j))).or_default() += games_ij;
    };
    let base = idx.get(&0).copied();
    for (a, b, p_a, weight) in games {
        if let (Some(&i), Some(&j)) = (idx.get(a), idx.get(b))
            && i != j
            && *weight > 0.0
        {
            add(i, j, p_a * weight, *weight, &mut w);
        }
    }
    if let Some(z) = base {
        for i in 0..n {
            if i != z {
                add(i, z, 0.5, 1.0, &mut w);
            }
        }
    }
    let mut pi = vec![1.0f64; n];
    for _ in 0..500 {
        let mut next = pi.clone();
        for i in 0..n {
            let mut denom = 0.0;
            for (&(x, y), &g) in &pairs {
                if x == i {
                    denom += g / (pi[i] + pi[y]);
                } else if y == i {
                    denom += g / (pi[i] + pi[x]);
                }
            }
            if denom > 0.0 {
                next[i] = (w[i].max(1e-6)) / denom;
            }
        }
        let norm = base.map(|z| next[z]).unwrap_or(1.0).max(1e-12);
        for v in next.iter_mut() {
            *v /= norm;
        }
        pi = next;
    }
    let p0 = base.map(|z| pi[z]).unwrap_or(1.0);
    ids.iter().enumerate().map(|(i, id)| (*id, pi[i] / (pi[i] + p0))).collect()
}

pub fn refit(work: &Path, cfg: &PrefConfig, ok_ids: &[usize]) -> Result<Ratings> {
    let judged = comparisons(work);
    let humans = preferences(work);
    let jmap: BTreeMap<(usize, usize, String), f64> = judged.iter().map(|c| ((c.a, c.b, c.item.clone()), c.p_a)).collect();
    let (mut labeled, mut agree) = (0usize, 0.0f64);
    for h in &humans {
        let (a, b, hp) = normalized(h.a, h.b, human_p(h));
        if let Some(&jp) = jmap.get(&(a, b, h.item.clone())) {
            labeled += 1;
            agree += if hp == 0.5 || jp == 0.5 {
                0.5
            } else if (hp > 0.5) == (jp > 0.5) {
                1.0
            } else {
                0.0
            };
        }
    }
    let alpha = (agree + cfg.judge_prior_agree * cfg.judge_prior_n) / (labeled as f64 + cfg.judge_prior_n);
    let judge_weight = (2.0 * alpha - 1.0).clamp(0.05, 1.0);
    let mut games: Vec<(usize, usize, f64, f64)> = judged.iter().map(|c| (c.a, c.b, c.p_a, judge_weight)).collect();
    let human_games: Vec<(usize, usize, f64, f64)> = humans.iter().map(|h| (h.a, h.b, human_p(h), cfg.human_weight)).collect();
    games.extend(human_games.iter().cloned());
    let combined = bradley_terry(ok_ids, &games);
    let human_only = if human_games.is_empty() { BTreeMap::new() } else { bradley_terry(ok_ids, &human_games) };
    let mut programs = BTreeMap::new();
    for &id in ok_ids {
        let vs_base: Vec<f64> = judged
            .iter()
            .filter_map(|c| match (c.a, c.b) {
                (0, x) if x == id => Some(1.0 - c.p_a),
                (x, 0) if x == id => Some(c.p_a),
                _ => None,
            })
            .collect();
        let hl = humans.iter().filter(|h| h.a == id || h.b == id).count();
        programs.insert(
            id,
            Rating {
                rating: if id == 0 { 0.5 } else { combined.get(&id).copied().unwrap_or(0.5) },
                judge_vs_base: if id == 0 {
                    0.5
                } else if vs_base.is_empty() {
                    -1.0
                } else {
                    vs_base.iter().sum::<f64>() / vs_base.len() as f64
                },
                human_rating: if hl == 0 && id != 0 { -1.0 } else { human_only.get(&id).copied().unwrap_or(-1.0) },
                human_labels: hl,
                judge_items: judged.iter().filter(|c| c.a == id || c.b == id).count(),
            },
        );
    }
    let r = Ratings { agreement: Agreement { labeled, agree, alpha, judge_weight }, programs };
    write_atomic(&work.join("ratings.json"), &crate::json::to_json_string_pretty(&r))?;
    Ok(r)
}

pub fn load_ratings(work: &Path) -> Option<Ratings> {
    crate::json::from_str::<Ratings>(&fs::read_to_string(work.join("ratings.json")).ok()?).ok()
}

#[derive(Clone, Debug, Default)]
pub struct Shown {
    pub text: String,
    pub images: Vec<PathBuf>,
}

impl ToJson for Shown {
    fn to_json(&self) -> Value {
        ObjBuilder::new()
            .field("text", &self.text)
            .field("images", &self.images)
            .build()
    }
}

impl FromJson for Shown {
    fn from_json(v: &Value) -> crate::Result<Self> {
        let mut r = ObjReader::new(v, "shown")?;
        let s = Shown {
            text: r.opt_or("text", String::new())?,
            images: r.opt_or("images", Vec::new())?,
        };
        Ok(s)
    }
}

#[derive(Clone, Debug)]
pub struct SurveyOption {
    pub id: String,
    pub label: String,
}

impl ToJson for SurveyOption {
    fn to_json(&self) -> Value {
        ObjBuilder::new()
            .field("id", &self.id)
            .field("label", &self.label)
            .build()
    }
}

impl FromJson for SurveyOption {
    fn from_json(v: &Value) -> crate::Result<Self> {
        let mut r = ObjReader::new(v, "survey_option")?;
        let o = SurveyOption {
            id: r.req("id")?,
            label: r.req("label")?,
        };
        Ok(o)
    }
}

#[derive(Clone, Debug)]
pub struct Hidden {
    pub a_program: usize,
    pub b_program: usize,
    pub judge_p_a: f64,
    pub priority: f64,
    pub reason: String,
}

impl ToJson for Hidden {
    fn to_json(&self) -> Value {
        ObjBuilder::new()
            .field("a_program", &self.a_program)
            .field("b_program", &self.b_program)
            .field("judge_p_a", &self.judge_p_a)
            .field("priority", &self.priority)
            .field("reason", &self.reason)
            .build()
    }
}

impl FromJson for Hidden {
    fn from_json(v: &Value) -> crate::Result<Self> {
        let mut r = ObjReader::new(v, "hidden")?;
        let h = Hidden {
            a_program: r.req("a_program")?,
            b_program: r.req("b_program")?,
            judge_p_a: r.req("judge_p_a")?,
            priority: r.opt_or("priority", 0.0)?,
            reason: r.opt_or("reason", String::new())?,
        };
        Ok(h)
    }
}

#[derive(Clone, Debug)]
pub struct Survey {
    pub version: u32,
    pub id: String,
    pub run: String,
    pub target: String,
    pub created_unix: u64,
    pub expires_unix: u64,
    pub audience: Vec<String>,
    pub kind: String,
    pub question: String,
    pub context: String,
    pub item: String,
    pub item_prompt: String,
    pub options: Vec<SurveyOption>,
    pub allow_comment: bool,
    pub shown: BTreeMap<String, Shown>,
    pub hidden: Hidden,
}

impl ToJson for Survey {
    fn to_json(&self) -> Value {
        ObjBuilder::new()
            .field("version", &self.version)
            .field("id", &self.id)
            .field("run", &self.run)
            .field("target", &self.target)
            .field("created_unix", &self.created_unix)
            .field("expires_unix", &self.expires_unix)
            .field("audience", &self.audience)
            .field("kind", &self.kind)
            .field("question", &self.question)
            .field("context", &self.context)
            .field("item", &self.item)
            .field("item_prompt", &self.item_prompt)
            .field("options", &self.options)
            .field("allow_comment", &self.allow_comment)
            .field("shown", &self.shown)
            .field("hidden", &self.hidden)
            .build()
    }
}

impl FromJson for Survey {
    fn from_json(v: &Value) -> crate::Result<Self> {
        let mut r = ObjReader::new(v, "survey")?;
        let s = Survey {
            version: r.opt_or("version", 1u32)?,
            id: r.req("id")?,
            run: r.opt_or("run", String::new())?,
            target: r.opt_or("target", String::new())?,
            created_unix: r.opt_or("created_unix", 0u64)?,
            expires_unix: r.opt_or("expires_unix", 0u64)?,
            audience: r.opt_or("audience", Vec::new())?,
            kind: r.opt_or("kind", "pairwise".into())?,
            question: r.opt_or("question", String::new())?,
            context: r.opt_or("context", String::new())?,
            item: r.opt_or("item", String::new())?,
            item_prompt: r.opt_or("item_prompt", String::new())?,
            options: r.opt_or("options", Vec::new())?,
            allow_comment: r.opt_or("allow_comment", true)?,
            shown: r.opt_or("shown", BTreeMap::new())?,
            hidden: r.req("hidden")?,
        };
        Ok(s)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Answer {
    pub id: String,
    pub choice: String,
    pub rater: String,
    pub comment: String,
    /// Unix timestamp in seconds (accepts fractional from JS).
    pub answered_unix: u64,
}

impl ToJson for Answer {
    fn to_json(&self) -> Value {
        ObjBuilder::new()
            .field("id", &self.id)
            .field("choice", &self.choice)
            .field("rater", &self.rater)
            .field("comment", &self.comment)
            .field("answered_unix", &self.answered_unix)
            .build()
    }
}

impl FromJson for Answer {
    fn from_json(v: &Value) -> crate::Result<Self> {
        let mut r = ObjReader::new(v, "answer")?;
        // answered_unix: accepts both integer and fractional (JS) timestamps.
        let answered_unix = if let Some(raw) = r.opt_raw("answered_unix") {
            raw.as_u64()
                .or_else(|| raw.as_f64().map(|f| f.max(0.0) as u64))
                .unwrap_or(0)
        } else {
            0
        };
        let a = Answer {
            id: r.opt_or("id", String::new())?,
            choice: r.opt_or("choice", String::new())?,
            rater: r.opt_or("rater", String::new())?,
            comment: r.opt_or("comment", String::new())?,
            answered_unix,
        };
        Ok(a)
    }
}

#[derive(Clone, Debug, Default)]
struct SavedItem {
    prompt: String,
    text: String,
    image: Option<PathBuf>,
}

impl FromJson for SavedItem {
    fn from_json(v: &Value) -> crate::Result<Self> {
        let mut r = ObjReader::new(v, "saved_item")?;
        let s = SavedItem {
            prompt: r.opt_or("prompt", String::new())?,
            text: r.opt_or("text", String::new())?,
            image: r.opt("image")?,
        };
        Ok(s)
    }
}

fn saved_items(work: &Path, id: usize) -> BTreeMap<String, SavedItem> {
    fs::read_to_string(work.join("programs").join(id.to_string()).join("items.json"))
        .ok()
        .and_then(|s| crate::json::from_str::<BTreeMap<String, SavedItem>>(&s).ok())
        .unwrap_or_default()
}

fn survey_dirs(work: &Path) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let s = work.join("surveys");
    let (p, a, d) = (s.join("pending"), s.join("answered"), s.join("done"));
    for x in [&p, &a, &d] {
        fs::create_dir_all(x)?;
    }
    Ok((p, a, d))
}

fn surveys_in(dir: &Path) -> Vec<Survey> {
    let mut v = Vec::new();
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        if let Ok(s) = fs::read_to_string(e.path()) {
            if let Ok(x) = crate::json::from_str::<Survey>(&s) {
                v.push(x);
            } else if let Ok(d) = crate::json::from_str::<Done>(&s) {
                v.push(d.survey);
            }
        }
    }
    v
}

#[derive(Clone, Debug)]
struct Done {
    survey: Survey,
    answer: Answer,
    preference: Option<Preference>,
}

impl ToJson for Done {
    fn to_json(&self) -> Value {
        ObjBuilder::new()
            .field("survey", &self.survey)
            .field("answer", &self.answer)
            .field("preference", &self.preference)
            .build()
    }
}

impl FromJson for Done {
    fn from_json(v: &Value) -> crate::Result<Self> {
        let mut r = ObjReader::new(v, "done")?;
        let d = Done {
            survey: r.req("survey")?,
            answer: r.opt_or("answer", Answer::default())?,
            preference: r.opt("preference")?,
        };
        Ok(d)
    }
}

fn hash(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

pub fn plan_surveys(work: &Path, cfg: &PrefConfig, target: &str, ratings: &Ratings, incumbent: usize, now: u64) -> Result<Vec<Survey>> {
    let (pending_dir, _, done_dir) = survey_dirs(work)?;
    let pending = surveys_in(&pending_dir);
    if pending.len() >= cfg.max_pending {
        return Ok(vec![]);
    }
    let room = (cfg.max_pending - pending.len()).min(cfg.per_round);
    let done = surveys_in(&done_dir);
    let humans = preferences(work);
    let rating = |id: usize| ratings.programs.get(&id).map(|r| r.rating).unwrap_or(0.5);
    let mut top: Vec<usize> = ratings.programs.keys().copied().filter(|id| *id != 0).collect();
    top.sort_by(|a, b| rating(*b).total_cmp(&rating(*a)));
    top.truncate(cfg.top);
    let mut contenders: BTreeSet<usize> = top.into_iter().collect();
    contenders.insert(incumbent);
    contenders.insert(0);
    let asked = |a: usize, b: usize, item: &str| {
        pending
            .iter()
            .chain(done.iter())
            .filter(|s| {
                let (x, y) = (s.hidden.a_program.min(s.hidden.b_program), s.hidden.a_program.max(s.hidden.b_program));
                x == a && y == b && s.item == item
            })
            .count()
    };
    let mut scored: Vec<(f64, f64, String, Comparison)> = Vec::new();
    for c in comparisons(work) {
        if !contenders.contains(&c.a) || !contenders.contains(&c.b) {
            continue;
        }
        let u = 1.0 - (2.0 * c.p_a - 1.0).abs();
        let hs: Vec<f64> = humans.iter().filter(|h| h.a.min(h.b) == c.a && h.a.max(h.b) == c.b).map(|h| normalized(h.a, h.b, human_p(h)).2).collect();
        let d = if !hs.is_empty() {
            let hm = hs.iter().sum::<f64>() / hs.len() as f64;
            if (hm - 0.5) * (c.p_a - 0.5) < 0.0 { 1.0 } else { 0.0 }
        } else {
            0.0
        };
        let involves = c.a == incumbent || c.b == incumbent;
        let gap = (rating(c.a) - rating(c.b)).abs();
        let relevance = if involves { 1.0 } else { 0.6 } * (-gap / 0.15).exp();
        let labels = humans.iter().filter(|h| h.a.min(h.b) == c.a && h.a.max(h.b) == c.b && h.item == c.item).count();
        let novelty = 1.0 / (1.0 + labels as f64 + asked(c.a, c.b, &c.item) as f64);
        if asked(c.a, c.b, &c.item) > 0 {
            continue;
        }
        let priority = relevance * novelty * (0.15 + u + d);
        let reason = if d > 0.0 {
            "judge disagrees with earlier human labels on this pair"
        } else if u > 0.6 {
            "judge is unsure"
        } else {
            "top candidate against the incumbent"
        };
        scored.push((priority, 1.0 - u, reason.into(), c));
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut chosen: Vec<(f64, String, Comparison)> = Vec::new();
    let mut per_pair: BTreeMap<(usize, usize), usize> = BTreeMap::new();
    let mut items_used: BTreeSet<String> = BTreeSet::new();
    let explore = room >= 3;
    for (p, _, reason, c) in &scored {
        if chosen.len() + usize::from(explore) >= room {
            break;
        }
        let k = (c.a, c.b);
        if per_pair.get(&k).copied().unwrap_or(0) >= 2 || items_used.contains(&c.item) {
            continue;
        }
        *per_pair.entry(k).or_default() += 1;
        items_used.insert(c.item.clone());
        chosen.push((*p, reason.clone(), c.clone()));
    }
    if explore {
        if let Some((p, _, _, c)) = scored
            .iter()
            .filter(|x| x.1 > 0.5 && !chosen.iter().any(|y| y.2.a == x.3.a && y.2.b == x.3.b && y.2.item == x.3.item))
            .max_by(|a, b| (a.0 * a.1).total_cmp(&(b.0 * b.1)))
        {
            chosen.push((*p, "calibration: the judge is confident here".into(), c.clone()));
        }
    }
    let run = work.file_name().and_then(|s| s.to_str()).unwrap_or("run").to_owned();
    let mut out = Vec::new();
    for (priority, reason, c) in chosen {
        let ia = saved_items(work, c.a);
        let ib = saved_items(work, c.b);
        let (Some(xa), Some(xb)) = (ia.get(&c.item), ib.get(&c.item)) else {
            continue;
        };
        let id = format!("{}-{}-{}v{}-{}", run, now, c.a, c.b, c.item)
            .chars()
            .map(|ch| if ch.is_ascii_alphanumeric() || ch == '-' { ch } else { '-' })
            .collect::<String>();
        let swap = hash(&id) & 1 == 1;
        let (first, second, pa, ida, idb) = if swap { (xb, xa, 1.0 - c.p_a, c.b, c.a) } else { (xa, xb, c.p_a, c.a, c.b) };
        let mut shown = BTreeMap::new();
        shown.insert("a".into(), Shown { text: first.text.clone(), images: first.image.iter().cloned().collect() });
        shown.insert("b".into(), Shown { text: second.text.clone(), images: second.image.iter().cloned().collect() });
        let prompt = if xa.prompt.is_empty() { c.item.clone() } else { xa.prompt.clone() };
        let s = Survey {
            version: 1,
            id: id.clone(),
            run: run.clone(),
            target: target.to_owned(),
            created_unix: now,
            expires_unix: now + cfg.expires_hours * 3600,
            audience: cfg.audience.clone(),
            kind: "pairwise".into(),
            question: cfg.question.replace("{item}", &prompt),
            context: cfg.context.clone(),
            item: c.item.clone(),
            item_prompt: prompt,
            options: vec![
                SurveyOption { id: "a".into(), label: "Answer A".into() },
                SurveyOption { id: "b".into(), label: "Answer B".into() },
                SurveyOption { id: "tie".into(), label: "About the same".into() },
            ],
            allow_comment: true,
            shown,
            hidden: Hidden { a_program: ida, b_program: idb, judge_p_a: pa, priority, reason },
        };
        write_atomic(&pending_dir.join(format!("{id}.json")), &crate::json::to_json_string_pretty(&s))?;
        out.push(s);
    }
    Ok(out)
}

pub fn ingest(work: &Path, now: u64) -> Result<Vec<Preference>> {
    let (pending_dir, answered_dir, done_dir) = survey_dirs(work)?;
    let mut prefs = Vec::new();
    for e in fs::read_dir(&answered_dir)?.flatten() {
        let path = e.path();
        if path.extension().and_then(|x| x.to_str()) != Some("json") {
            continue;
        }
        let answer = match crate::json::from_str::<Answer>(&fs::read_to_string(&path)?) {
            Ok(a) => a,
            Err(err) => {
                eprintln!("nanoevolve: skipping unreadable answer {}: {err}", path.display());
                continue;
            }
        };
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_owned();
        let id = if answer.id.is_empty() { stem.split('.').next().unwrap_or("").to_owned() } else { answer.id.clone() };
        let pending_path = pending_dir.join(format!("{id}.json"));
        let done_path = done_dir.join(format!("{id}.json"));
        let survey = fs::read_to_string(&pending_path)
            .ok()
            .and_then(|s| crate::json::from_str::<Survey>(&s).ok())
            .or_else(|| fs::read_to_string(&done_path).ok().and_then(|s| crate::json::from_str::<Done>(&s).ok()).map(|d| d.survey));
        let Some(survey) = survey else { continue };
        let winner = match answer.choice.as_str() {
            "a" => Some("a"),
            "b" => Some("b"),
            "tie" => Some("tie"),
            "both_bad" => Some("both_bad"),
            _ => None,
        };
        let preference = winner.map(|w| Preference {
            a: survey.hidden.a_program,
            b: survey.hidden.b_program,
            item: survey.item.clone(),
            winner: w.into(),
            rater: answer.rater.clone(),
            survey: id.clone(),
            comment: answer.comment.clone(),
            unix: if answer.answered_unix > 0 { answer.answered_unix } else { now },
        });
        if let Some(p) = &preference {
            append_jsonl(&work.join("preferences.jsonl"), std::slice::from_ref(p))?;
            prefs.push(p.clone());
        }
        let target = if done_path.exists() {
            let mut n = 2;
            while done_dir.join(format!("{id}.{n}.json")).exists() {
                n += 1;
            }
            done_dir.join(format!("{id}.{n}.json"))
        } else {
            done_path.clone()
        };
        let done = Done { survey, answer, preference };
        write_atomic(&target, &crate::json::to_json_string_pretty(&done))?;
        let _ = fs::remove_file(&pending_path);
        let _ = fs::remove_file(&path);
    }
    for s in surveys_in(&pending_dir) {
        if s.expires_unix > 0 && s.expires_unix < now {
            let id = s.id.clone();
            let done = Done {
                survey: s,
                answer: Answer { id: id.clone(), choice: "expired".into(), ..Default::default() },
                preference: None,
            };
            write_atomic(&done_dir.join(format!("{id}.json")), &crate::json::to_json_string_pretty(&done))?;
            let _ = fs::remove_file(pending_dir.join(format!("{id}.json")));
        }
    }
    Ok(prefs)
}

pub fn pending_count(work: &Path) -> usize {
    fs::read_dir(work.join("surveys").join("pending")).map(|d| d.flatten().count()).unwrap_or(0)
}

pub fn recent_feedback(work: &Path, limit: usize) -> Vec<Preference> {
    let mut v = preferences(work);
    v.sort_by_key(|p| std::cmp::Reverse(p.unix));
    v.truncate(limit);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ne-prefs-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn cfg() -> PrefConfig {
        crate::json::from_str("{}").unwrap()
    }

    #[test]
    fn bradley_terry_orders_and_anchors_the_baseline() {
        let games = vec![(1, 0, 0.7, 1.0), (2, 0, 0.9, 1.0), (2, 1, 0.75, 1.0)];
        let r = bradley_terry(&[0, 1, 2], &games);
        assert!((r[&0] - 0.5).abs() < 1e-9);
        assert!(r[&2] > r[&1] && r[&1] > 0.5, "{r:?}");
    }

    #[test]
    fn drop_comparisons_removes_only_the_programs_own_verdicts() {
        let w = tmp("drop");
        let c = vec![
            Comparison { a: 1, b: 0, item: "q1".into(), p_a: 0.8, ..Default::default() },
            Comparison { a: 2, b: 1, item: "q1".into(), p_a: 0.6, ..Default::default() },
            Comparison { a: 2, b: 0, item: "q1".into(), p_a: 0.7, ..Default::default() },
        ];
        append_jsonl(&w.join("comparisons.jsonl"), &c).unwrap();
        assert_eq!(judged_against(&w, 1), vec![2]);
        assert_eq!(judged_against(&w, 2), Vec::<usize>::new());
        assert_eq!(human_data_about(&w, 2), 0);
        append_jsonl(&w.join("preferences.jsonl"), &[Preference { a: 2, b: 0, item: "q1".into(), winner: "a".into(), ..Default::default() }]).unwrap();
        assert_eq!(human_data_about(&w, 2), 1);
        assert_eq!(drop_comparisons(&w, 2).unwrap(), 2);
        let left = comparisons(&w);
        assert_eq!(left.len(), 1);
        assert!(left.iter().all(|c| c.a != 2 && c.b != 2));
    }

    #[test]
    fn human_labels_that_contradict_the_judge_lower_its_weight_and_win() {
        let w = tmp("contradict");
        let mut c = Vec::new();
        for i in 0..6 {
            c.push(Comparison { a: 1, b: 0, item: format!("q{i}"), p_a: 0.8, source: "judge".into(), ..Default::default() });
        }
        append_jsonl(&w.join("comparisons.jsonl"), &c).unwrap();
        let before = refit(&w, &cfg(), &[0, 1]).unwrap();
        assert!(before.programs[&1].rating > 0.6);
        let h: Vec<Preference> = (0..6).map(|i| Preference { a: 1, b: 0, item: format!("q{i}"), winner: "b".into(), ..Default::default() }).collect();
        append_jsonl(&w.join("preferences.jsonl"), &h).unwrap();
        let after = refit(&w, &cfg(), &[0, 1]).unwrap();
        assert!(after.agreement.alpha < 0.5, "{:?}", after.agreement);
        assert!(after.programs[&1].rating < 0.5, "{:?}", after.programs[&1]);
        assert!(after.programs[&1].human_rating < 0.5);
    }

    #[test]
    fn surveys_round_trip_into_preferences() {
        let w = tmp("roundtrip");
        for id in [0usize, 1, 2] {
            let d = w.join("programs").join(id.to_string());
            fs::create_dir_all(&d).unwrap();
            // Write items.json using our json module
            let mut items_map = std::collections::BTreeMap::new();
            for q in &["q1", "q2", "q3", "q4"] {
                let item_val = crate::json!({
                    "prompt": format!("question {q}"),
                    "text": format!("answer of {id} to {q}")
                });
                items_map.insert(q.to_string(), item_val);
            }
            let items_json = crate::json::to_string(&crate::json::Value::Object(items_map));
            fs::write(d.join("items.json"), items_json).unwrap();
        }
        let rows = vec![
            Comparison { a: 1, b: 0, item: "q1".into(), p_a: 0.52, ..Default::default() },
            Comparison { a: 1, b: 0, item: "q2".into(), p_a: 0.95, ..Default::default() },
            Comparison { a: 2, b: 0, item: "q3".into(), p_a: 0.6, ..Default::default() },
            Comparison { a: 2, b: 1, item: "q4".into(), p_a: 0.49, ..Default::default() },
        ];
        append_jsonl(&w.join("comparisons.jsonl"), &rows).unwrap();
        let r = refit(&w, &cfg(), &[0, 1, 2]).unwrap();
        let s = plan_surveys(&w, &cfg(), "t", &r, 1, 1000).unwrap();
        assert_eq!(s.len(), 3, "{s:?}");
        assert!(s.iter().any(|x| x.item == "q4"));
        assert!(s.iter().any(|x| x.hidden.reason.starts_with("calibration")));
        assert!(
            plan_surveys(&w, &cfg(), "t", &r, 1, 1001)
                .unwrap()
                .iter()
                .all(|x| !s.iter().any(|y| y.item == x.item && y.hidden.a_program == x.hidden.a_program && y.hidden.b_program == x.hidden.b_program))
        );
        let q4 = s.iter().find(|x| x.item == "q4").unwrap();
        let a = Answer { id: q4.id.clone(), choice: "a".into(), rater: "tester".into(), comment: "shorter".into(), answered_unix: 5 };
        fs::write(w.join("surveys/answered").join(format!("{}.json", q4.id)), crate::json::to_json_string(&a)).unwrap();
        let got = ingest(&w, 2000).unwrap();
        assert_eq!(got.len(), 1);
        let winner_program = if got[0].winner == "a" { got[0].a } else { got[0].b };
        assert_eq!(winner_program, q4.hidden.a_program, "the label names the program shown as a");
        assert!(w.join("surveys/done").join(format!("{}.json", q4.id)).exists());
        assert!(!w.join("surveys/pending").join(format!("{}.json", q4.id)).exists());
        let b = r#"{"choice": "both_bad", "rater": "second", "comment": "", "answered_unix": 1796170000.5}"#;
        fs::write(w.join("surveys/answered").join(format!("{}.m2.json", q4.id)), b).unwrap();
        let got2 = ingest(&w, 2001).unwrap();
        assert_eq!(got2.len(), 1);
        assert_eq!(got2[0].winner, "both_bad");
        assert!(w.join("surveys/done").join(format!("{}.2.json", q4.id)).exists());
        assert!(refit(&w, &cfg(), &[0, 1, 2]).is_ok());
        ingest(&w, 10_000_000).unwrap();
        assert_eq!(pending_count(&w), 0);
        assert_eq!(preferences(&w).len(), 2);
    }
}
