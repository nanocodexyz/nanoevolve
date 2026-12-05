//! Preference fitness for quality targets: pairwise comparisons from an LLM judge and from people,
//! a Bradley-Terry fit over both, and surveys that ask people about the pairs whose outcome is most
//! uncertain and most decision-relevant.
//!
//! Files under work_dir (all append-only JSONL except ratings.json and the survey folders):
//! - comparisons.jsonl: judge verdicts the evaluator returned ({a, b, item, p_a, source, reason}).
//! - preferences.jsonl: human labels ingested from answered surveys ({a, b, item, winner, rater, ...}).
//! - ratings.json: the latest fit, which the orchestrator reads as each program's score.
//! - surveys/pending/<id>.json, surveys/answered/<id>.json, surveys/done/<id>.json: see SURVEYS.md.
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Deserialize, Clone, Debug)]
pub struct PrefConfig {
    /// Write a survey round after every this many finished programs (0: only on demand).
    #[serde(default = "d_every")]
    pub every: usize,
    /// Pairs per round.
    #[serde(default = "d_per_round")]
    pub per_round: usize,
    /// Never keep more than this many surveys pending.
    #[serde(default = "d_max_pending")]
    pub max_pending: usize,
    /// How many of the best programs a round considers besides the incumbent and the baseline.
    #[serde(default = "d_top")]
    pub top: usize,
    /// Who should answer: roles, teams or names for whatever delivers surveys to resolve.
    #[serde(default)]
    pub audience: Vec<String>,
    /// The question shown to raters; {item} is replaced by the item's prompt (such as the visitor's question).
    #[serde(default = "d_question")]
    pub question: String,
    /// One or two sentences of context shown above the options.
    #[serde(default)]
    pub context: String,
    #[serde(default = "d_expires")]
    pub expires_hours: u64,
    /// Weight of one human label relative to one judge verdict of a perfectly reliable judge.
    #[serde(default = "d_human_weight")]
    pub human_weight: f64,
    /// Prior judge-human agreement and its pseudo-count, before any human labels exist.
    #[serde(default = "d_prior_agree")]
    pub judge_prior_agree: f64,
    #[serde(default = "d_prior_n")]
    pub judge_prior_n: f64,
}
fn d_every() -> usize {
    3
}
fn d_per_round() -> usize {
    3
}
fn d_max_pending() -> usize {
    9
}
fn d_top() -> usize {
    3
}
fn d_question() -> String {
    "Which answer would you rather see for: {item}".into()
}
fn d_expires() -> u64 {
    48
}
fn d_human_weight() -> f64 {
    3.0
}
fn d_prior_agree() -> f64 {
    0.75
}
fn d_prior_n() -> f64 {
    4.0
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Comparison {
    pub a: usize,
    pub b: usize,
    pub item: String,
    /// Probability that a is better than b, averaged over both presentation orders.
    pub p_a: f64,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub reason: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Preference {
    pub a: usize,
    pub b: usize,
    pub item: String,
    /// "a", "b", "tie" or "both_bad", relative to a and b above (not to the order a rater saw).
    /// "both_bad" counts as a tie in the fit and is kept as a signal that neither answer is good.
    pub winner: String,
    #[serde(default)]
    pub rater: String,
    #[serde(default)]
    pub survey: String,
    #[serde(default)]
    pub comment: String,
    #[serde(default)]
    pub unix: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Rating {
    /// Bradley-Terry probability of beating the baseline, from judge and human games together.
    pub rating: f64,
    /// Mean judge probability of beating the baseline over its items, or -1 if never judged against it.
    pub judge_vs_base: f64,
    /// Bradley-Terry probability of beating the baseline from human labels alone, or -1 without any.
    pub human_rating: f64,
    pub human_labels: usize,
    pub judge_items: usize,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Agreement {
    pub labeled: usize,
    pub agree: f64,
    pub alpha: f64,
    pub judge_weight: f64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Ratings {
    pub agreement: Agreement,
    pub programs: BTreeMap<usize, Rating>,
}

fn read_jsonl<T: for<'de> Deserialize<'de>>(path: &Path) -> Vec<T> {
    fs::read_to_string(path).unwrap_or_default().lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

pub fn append_jsonl<T: Serialize>(path: &Path, rows: &[T]) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut f = fs::OpenOptions::new().create(true).append(true).open(path)?;
    for r in rows {
        writeln!(f, "{}", serde_json::to_string(r)?)?;
    }
    Ok(())
}

fn write_atomic(path: &Path, body: &str) -> Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, body)?;
    fs::rename(tmp, path)?;
    Ok(())
}

/// Programs whose own evaluation judged them against `id` as an opponent.
pub fn judged_against(work: &Path, id: usize) -> Vec<usize> {
    let mut by: Vec<usize> = read_jsonl::<Comparison>(&work.join("comparisons.jsonl")).iter().filter(|c| c.b == id && c.a != id).map(|c| c.a).collect();
    by.sort_unstable();
    by.dedup();
    by
}

/// Human data about `id`'s answers: labels in preferences.jsonl plus surveys still pending or answered
/// but not yet ingested. A re-evaluation would leave all of it describing answers that are gone.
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
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) else {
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

/// Drops the verdicts from `id`'s own evaluation (rows with `id` as the candidate), such as before a
/// re-evaluation replaces its answers. Callers refuse this for a program others were judged against.
pub fn drop_comparisons(work: &Path, id: usize) -> Result<usize> {
    let path = work.join("comparisons.jsonl");
    let all = read_jsonl::<Comparison>(&path);
    let kept: Vec<&Comparison> = all.iter().filter(|c| c.a != id).collect();
    let dropped = all.len() - kept.len();
    if dropped > 0 {
        let body = kept.iter().map(|c| serde_json::to_string(c).map(|s| s + "\n")).collect::<std::result::Result<String, _>>()?;
        write_atomic(&path, &body)?;
    }
    Ok(dropped)
}

pub fn comparisons(work: &Path) -> Vec<Comparison> {
    // The latest verdict per (a, b, item) wins, so a re-judged pair replaces its old verdict.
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

/// p in [0,1] that a beat b in a human label.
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

/// Bradley-Terry by minorization-maximization over soft, weighted games. Each program also plays one
/// virtual drawn game against the baseline (id 0) so that every strength stays finite. Returns each
/// program's probability of beating the baseline.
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

/// Fits ratings for the given programs (those that passed their gates, baseline included) from every
/// judge verdict and human label, and writes work_dir/ratings.json.
pub fn refit(work: &Path, cfg: &PrefConfig, ok_ids: &[usize]) -> Result<Ratings> {
    let judged = comparisons(work);
    let humans = preferences(work);
    let jmap: BTreeMap<(usize, usize, String), f64> = judged.iter().map(|c| ((c.a, c.b, c.item.clone()), c.p_a)).collect();
    // Judge-human agreement on the pairs people labeled, with a prior so the judge counts before any labels.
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
    write_atomic(&work.join("ratings.json"), &serde_json::to_string_pretty(&r)?)?;
    Ok(r)
}

pub fn load_ratings(work: &Path) -> Option<Ratings> {
    serde_json::from_str(&fs::read_to_string(work.join("ratings.json")).ok()?).ok()
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Shown {
    pub text: String,
    #[serde(default)]
    pub images: Vec<PathBuf>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SurveyOption {
    pub id: String,
    pub label: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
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
    /// What the rater sees as option "a" and option "b". The order is randomized per survey.
    pub shown: BTreeMap<String, Shown>,
    /// Which program each shown option is. Transports must not show this to raters.
    pub hidden: Hidden,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Hidden {
    pub a_program: usize,
    pub b_program: usize,
    pub judge_p_a: f64,
    pub priority: f64,
    pub reason: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Answer {
    #[serde(default)]
    pub id: String,
    /// "a", "b", "tie", "both_bad" or "skip", in the shown order.
    pub choice: String,
    #[serde(default)]
    pub rater: String,
    #[serde(default)]
    pub comment: String,
    #[serde(default, deserialize_with = "unix_secs")]
    pub answered_unix: u64,
}

/// Accepts whole or fractional Unix seconds, so an answer written from a JavaScript timestamp parses.
fn unix_secs<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<u64, D::Error> {
    let v = <serde_json::Value as serde::Deserialize>::deserialize(d)?;
    Ok(v.as_u64().or_else(|| v.as_f64().map(|f| f.max(0.0) as u64)).unwrap_or(0))
}

/// An item as the evaluator saved it in programs/<id>/items.json.
#[derive(Deserialize, Clone, Debug, Default)]
struct SavedItem {
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    image: Option<PathBuf>,
}

fn saved_items(work: &Path, id: usize) -> BTreeMap<String, SavedItem> {
    fs::read_to_string(work.join("programs").join(id.to_string()).join("items.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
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
            if let Ok(x) = serde_json::from_str::<Survey>(&s) {
                v.push(x);
            } else if let Ok(d) = serde_json::from_str::<Done>(&s) {
                v.push(d.survey);
            }
        }
    }
    v
}

#[derive(Serialize, Deserialize)]
struct Done {
    survey: Survey,
    answer: Answer,
    preference: Option<Preference>,
}

fn hash(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Chooses up to per_round pairs and writes them to surveys/pending. ok_ids holds programs that
/// passed their gates; ratings is the current fit; incumbent is the current best program.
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
        // Disagreement: people already labeled this program pair on other items and preferred the side
        // the judge ranks lower.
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
        // Confidence of the judge, used to pick one calibration pair per round.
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
        // One calibration pair: the most relevant pair where the judge is confident, so judge-human
        // agreement is measured on confident verdicts too, not only on coin flips.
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
        write_atomic(&pending_dir.join(format!("{id}.json")), &serde_json::to_string_pretty(&s)?)?;
        out.push(s);
    }
    Ok(out)
}

/// Reads surveys/answered/*.json, appends each answer to preferences.jsonl in program terms, and moves
/// the survey with its answer to surveys/done/. Expired pending surveys move to done without a label.
pub fn ingest(work: &Path, now: u64) -> Result<Vec<Preference>> {
    let (pending_dir, answered_dir, done_dir) = survey_dirs(work)?;
    let mut prefs = Vec::new();
    for e in fs::read_dir(&answered_dir)?.flatten() {
        let path = e.path();
        if path.extension().and_then(|x| x.to_str()) != Some("json") {
            continue;
        }
        let answer = match serde_json::from_str::<Answer>(&fs::read_to_string(&path)?) {
            Ok(a) => a,
            Err(err) => {
                eprintln!("nanoevolve: skipping unreadable answer {}: {err}", path.display());
                continue;
            }
        };
        // answered/<id>.json, or answered/<id>.<rater>.json when several people answer one survey.
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_owned();
        let id = if answer.id.is_empty() { stem.split('.').next().unwrap_or("").to_owned() } else { answer.id.clone() };
        let pending_path = pending_dir.join(format!("{id}.json"));
        let done_path = done_dir.join(format!("{id}.json"));
        // A later rater's answer finds the survey in done/, where the first answer moved it.
        let survey = fs::read_to_string(&pending_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Survey>(&s).ok())
            .or_else(|| fs::read_to_string(&done_path).ok().and_then(|s| serde_json::from_str::<Done>(&s).ok()).map(|d| d.survey));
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
        write_atomic(&target, &serde_json::to_string_pretty(&done)?)?;
        let _ = fs::remove_file(&pending_path);
        let _ = fs::remove_file(&path);
    }
    for s in surveys_in(&pending_dir) {
        if s.expires_unix > 0 && s.expires_unix < now {
            let id = s.id.clone();
            let done = Done { survey: s, answer: Answer { id: id.clone(), choice: "expired".into(), ..Default::default() }, preference: None };
            write_atomic(&done_dir.join(format!("{id}.json")), &serde_json::to_string_pretty(&done)?)?;
            let _ = fs::remove_file(pending_dir.join(format!("{id}.json")));
        }
    }
    Ok(prefs)
}

pub fn pending_count(work: &Path) -> usize {
    fs::read_dir(work.join("surveys").join("pending")).map(|d| d.flatten().count()).unwrap_or(0)
}

/// Recent human labels with comments, for mutation prompts (reflective evolution on human feedback).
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
        serde_json::from_str("{}").unwrap()
    }

    #[test]
    fn bradley_terry_orders_and_anchors_the_baseline() {
        // 2 beats 1 beats 0, softly.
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
            let items: BTreeMap<String, serde_json::Value> = ["q1", "q2", "q3", "q4"]
                .iter()
                .map(|q| (q.to_string(), serde_json::json!({"prompt": format!("question {q}"), "text": format!("answer of {id} to {q}")})))
                .collect();
            fs::write(d.join("items.json"), serde_json::to_string(&items).unwrap()).unwrap();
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
        // The most uncertain pair with the incumbent comes first; one calibration pair is kept.
        assert!(s.iter().any(|x| x.item == "q4"));
        assert!(s.iter().any(|x| x.hidden.reason.starts_with("calibration")));
        // A second round does not repeat pending pairs.
        assert!(
            plan_surveys(&w, &cfg(), "t", &r, 1, 1001)
                .unwrap()
                .iter()
                .all(|x| !s.iter().any(|y| y.item == x.item && y.hidden.a_program == x.hidden.a_program && y.hidden.b_program == x.hidden.b_program))
        );
        // Answer the q4 survey with the shown "a" option and ingest.
        let q4 = s.iter().find(|x| x.item == "q4").unwrap();
        let a = Answer { id: q4.id.clone(), choice: "a".into(), rater: "tester".into(), comment: "shorter".into(), answered_unix: 5 };
        fs::write(w.join("surveys/answered").join(format!("{}.json", q4.id)), serde_json::to_string(&a).unwrap()).unwrap();
        let got = ingest(&w, 2000).unwrap();
        assert_eq!(got.len(), 1);
        let winner_program = if got[0].winner == "a" { got[0].a } else { got[0].b };
        assert_eq!(winner_program, q4.hidden.a_program, "the label names the program shown as a");
        assert!(w.join("surveys/done").join(format!("{}.json", q4.id)).exists());
        assert!(!w.join("surveys/pending").join(format!("{}.json", q4.id)).exists());
        // A second rater answers the same survey (file per rater), with both_bad.
        // Written as SURVEYS.md tells the driving agent: no "id" key, and a fractional timestamp.
        let b = r#"{"choice": "both_bad", "rater": "second", "comment": "", "answered_unix": 1796170000.5}"#;
        fs::write(w.join("surveys/answered").join(format!("{}.m2.json", q4.id)), b).unwrap();
        let got2 = ingest(&w, 2001).unwrap();
        assert_eq!(got2.len(), 1);
        assert_eq!(got2[0].winner, "both_bad");
        assert!(w.join("surveys/done").join(format!("{}.2.json", q4.id)).exists());
        assert!(refit(&w, &cfg(), &[0, 1, 2]).is_ok());
        // Expiry moves the rest to done without labels.
        ingest(&w, 10_000_000).unwrap();
        assert_eq!(pending_count(&w), 0);
        assert_eq!(preferences(&w).len(), 2);
    }
}
