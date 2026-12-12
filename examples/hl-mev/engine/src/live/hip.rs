//! Read-only HyperCore market telemetry. Each row is a real book sample.
//! A price difference is not a position, an atomic execution, or earned PnL.
use futures_util::future::join_all;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const FRESH_MS: u64 = 500;
const PAIRS_PER_SAMPLE: usize = 2;
const MAX_OUTCOMES: usize = 12;
const INFO: &str = "https://api.hyperliquid.xyz/info";
type Books = BTreeMap<String, Book>;

fn decimal(v: &Value) -> Option<f64> {
    let n = v.as_str()?.parse::<f64>().ok()?;
    (n.is_finite() && n > 0.).then_some(n)
}

struct Market {
    name: String,
    quote: u64,
    oracle: f64,
}
#[derive(Clone, Copy)]
struct Book {
    bid: Option<f64>,
    ask: Option<f64>,
}

fn top(side: &Value) -> Option<f64> {
    let x = side.as_array()?.first()?;
    decimal(&x["sz"])?;
    decimal(&x["px"])
}

fn read_book(coin: &str, book: &Value, now: u64) -> Result<Book, &'static str> {
    if book["coin"].as_str() != Some(coin) || book["levels"].as_array().map(Vec::len) != Some(2) {
        return Err("invalid");
    }
    let t = book["time"].as_u64().ok_or("invalid")?;
    if now.checked_sub(t).is_none_or(|age| age > FRESH_MS) {
        return Err("stale");
    }
    let bid = top(&book["levels"][0]);
    let ask = top(&book["levels"][1]);
    if bid.zip(ask).is_some_and(|(b, a)| b >= a) {
        return Err("crossed");
    }
    if bid.is_none() && ask.is_none() {
        return Err("empty");
    }
    Ok(Book { bid, ask })
}

async fn info(c: &reqwest::Client, body: Value) -> Option<Value> {
    c.post(INFO).json(&body).send().await.ok()?.error_for_status().ok()?.json().await.ok()
}

fn dex_names(v: &Value) -> BTreeSet<&str> {
    v.as_array().into_iter().flatten().filter_map(|x| x["name"].as_str().or_else(|| x.as_str())).filter(|s| !s.is_empty() && s.len() <= 32).take(32).collect()
}
fn markets(name: &str, v: &Value) -> Option<Vec<Market>> {
    let quote = v[0]["collateralToken"].as_u64()?;
    let u = v[0]["universe"].as_array()?;
    let a = v[1].as_array()?;
    if u.len() != a.len() || u.len() > 4096 {
        return None;
    }
    Some(
        u.iter()
            .zip(a)
            .filter_map(|(m, q)| {
                let id = m["name"].as_str()?;
                if m["isDelisted"] == true || id.split_once(':')?.0 != name {
                    return None;
                }
                decimal(&q["midPx"])?;
                Some(Market { name: id.to_string(), quote, oracle: decimal(&q["oraclePx"])? })
            })
            .collect(),
    )
}

fn spot_pair(m: &Value) -> Option<String> {
    let tokens = m["tokens"].as_array()?;
    let find = |s: &str| tokens.iter().find(|x| x["name"] == s)?["index"].as_u64();
    let pair = json!([find("HYPE")?, find("USDC")?]);
    m["universe"].as_array()?.iter().find(|v| v["tokens"] == pair)?["name"].as_str().map(str::to_string)
}

fn outcome_set(q: &Value) -> Option<Vec<String>> {
    if !q["settledNamedOutcomes"].as_array()?.is_empty() {
        return None;
    }
    let named = q["namedOutcomes"].as_array()?;
    if named.is_empty() || named.len() >= MAX_OUTCOMES {
        return None;
    }
    let names: BTreeSet<_> =
        std::iter::once(&q["fallbackOutcome"]).chain(named).map(|v| Some(format!("#{}", v.as_u64()?.checked_mul(10)?))).collect::<Option<_>>()?;
    (names.len() == named.len() + 1).then(|| names.into_iter().collect())
}

fn pair(a: &str, b: &str, books: &Books) -> Option<Value> {
    let x = books.get(a)?;
    let y = books.get(b)?;
    let ab = 10000. * (y.bid? / x.ask? - 1.);
    let ba = 10000. * (x.bid? / y.ask? - 1.);
    let (buy, sell) = if ab >= ba { (a, b) } else { (b, a) };
    Some(json!({"buy":buy,"sell":sell,"gross_top_bps":ab.max(ba)}))
}

// YES and NO sides of one outcome use the same liquidity. Only compare
// different outcomes of one question. A complete YES basket needs the
// fallback. A subset of k different NOs pays at least k-1 on resolution.
fn basket(names: &[String], books: &Books) -> Value {
    let asks: Option<f64> = names.iter().map(|k| books.get(k)?.ask).sum();
    let bids: Vec<f64> = names.iter().filter_map(|k| books.get(k)?.bid).collect();
    let no = (bids.len() >= 2).then(|| bids.iter().sum::<f64>() - 1.);
    json!({"outcomes":names,"yes_complete_gross":asks.map(|v|1.-v),"no_subset_size":bids.len(),"no_subset_gross":no})
}

fn comparable(a: &Market, b: &Market) -> bool {
    let Some((ad, an)) = a.name.split_once(':') else {
        return false;
    };
    let Some((bd, bn)) = b.name.split_once(':') else {
        return false;
    };
    ad != bd && an == bn && a.quote == b.quote && (a.oracle / b.oracle - 1.).abs() < 0.01
}

/// Metadata is captured once per session. Rotate fresh L2 requests within the
/// public API weight budget. A missed or stale request is never a zero spread.
pub async fn run_hip_shadow(rpc: &str, count: usize) -> Result<Vec<Value>, String> {
    if !(1..=128).contains(&count) {
        return Err("hip-shadow expects 1..=128 samples".into());
    }
    let client = reqwest::Client::builder().timeout(Duration::from_secs(5)).build().map_err(|_| "http client")?;
    let (d, s, o) =
        tokio::join!(info(&client, json!({"type":"perpDexs"})), info(&client, json!({"type":"spotMeta"})), info(&client, json!({"type":"outcomeMeta"})));
    let dexs = d.ok_or("perpDexs unavailable")?;
    let spot = s.ok_or("spotMeta unavailable")?;
    let outcomes = o.ok_or("outcomeMeta unavailable")?;
    let ds = dex_names(&dexs);
    let spot_hype = spot_pair(&spot).ok_or("HYPE spot pair unavailable")?;
    let mut symbols = Vec::new();
    let mut missing = Vec::new();
    for name in &ds {
        let raw = info(&client, json!({"type":"metaAndAssetCtxs","dex":name})).await;
        if let Some(v) = raw.as_ref().and_then(|v| markets(name, v)) {
            symbols.extend(v);
        } else {
            missing.push(*name);
        }
    }
    let mut groups: BTreeMap<&str, Vec<&Market>> = BTreeMap::new();
    for m in &symbols {
        if let Some((_, suffix)) = m.name.split_once(':') {
            groups.entry(suffix).or_default().push(m);
        }
    }
    let mut pairs = Vec::new();
    for group in groups.values() {
        for (i, a) in group.iter().enumerate() {
            for b in &group[i + 1..] {
                if comparable(a, b) {
                    pairs.push((&a.name, &b.name));
                }
            }
        }
    }
    let qs: Vec<_> = outcomes["questions"].as_array().ok_or("missing questions")?.iter().filter_map(outcome_set).collect();
    let meta = json!({"hip3_dexs":ds.len(),"hip3_missing":missing,"hip3_markets":symbols.len(),"hip3_symbol_matches":pairs.len(),
        "hip4_outcomes":outcomes["outcomes"].as_array().map(Vec::len),"hip4_question_sets":qs.len(),
        "spot_pairs":spot["universe"].as_array().map(Vec::len),"hip2_active_grids":null});
    let mut samples = Vec::with_capacity(count);
    for round in 0..count {
        if round > 0 {
            tokio::time::sleep(Duration::from_millis(3500)).await;
        }
        // The EVM block is context only. Do not hold a fresh order book
        // behind an unrelated full-block fetch.
        let height = tokio::time::timeout(Duration::from_secs(4), super::fetch_block(rpc, None)).await;
        let start = Instant::now();
        let selects: Vec<_> = (0..PAIRS_PER_SAMPLE.min(pairs.len())).map(|j| pairs[(PAIRS_PER_SAMPLE * round + j) % pairs.len()]).collect();
        let group = qs.get(round % qs.len().max(1));
        let mut names = BTreeSet::from(["HYPE", spot_hype.as_str()]);
        for (a, b) in &selects {
            names.insert(a);
            names.insert(b);
        }
        if let Some(nameset) = group {
            for k in nameset {
                names.insert(k);
            }
        }
        let requests = names.iter().map(|&name| info(&client, json!({"type":"l2Book","coin":name})));
        let replies = join_all(requests).await;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| "clock")?.as_millis() as u64;
        let block = height.ok().and_then(Result::ok).and_then(|v| u64::from_str_radix(v["number"].as_str()?.trim_start_matches("0x"), 16).ok());
        let mut books = Books::new();
        let mut rejected = BTreeMap::new();
        for (&k, r) in names.iter().zip(replies) {
            match r.as_ref().ok_or("request").and_then(|v| read_book(k, v, now)) {
                Ok(b) => {
                    books.insert(k.to_string(), b);
                }
                Err(reason) => {
                    rejected.insert(k, reason);
                }
            }
        }
        let comparisons: Vec<_> = selects.iter().map(|(a, b)| json!({"symbols":[a,b],"spread":pair(a,b,&books)})).collect();
        samples.push(json!({"mode":"gross_only_no_fills","metadata":meta,"block_context":block,"asof_ms":now,
            "fetch_ms":start.elapsed().as_millis(),"requested":names.len(),"fresh":books.len(),"rejected":rejected,
            "spot_perp":pair(&spot_hype,"HYPE",&books),"hip3":comparisons,"hip4":group.map(|n|basket(n,&books))}));
    }
    Ok(samples)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn real_dex_shape_and_same_symbol_do_not_imply_equivalence() {
        let v = json!([null,{"name":"xyz"},{"name":"xyz"},{"name":"io"}]);
        assert_eq!(dex_names(&v).len(), 2);
        let x = Market { name: "xyz:STX".into(), quote: 0, oracle: 300. };
        for (name, quote, oracle) in [("STX", 0, 1.), ("io:STX", 5, 300.), ("io:STX", 0, 30.), ("xyz:STX", 0, 300.)] {
            assert!(!comparable(&x, &Market { name: name.into(), quote, oracle }));
        }
    }
    #[test]
    fn outcome_baskets_include_fallback_and_exclude_partial_asks() {
        let q = json!({"fallbackOutcome":3,"namedOutcomes":[1,2],"settledNamedOutcomes":[]});
        let names = outcome_set(&q).unwrap();
        let mut books = Books::new();
        for k in &names[..2] {
            books.insert(k.clone(), Book { bid: Some(0.3), ask: Some(0.32) });
        }
        assert!(basket(&names, &books)["yes_complete_gross"].is_null());
        books.insert("#30".into(), Book { bid: Some(0.29), ask: Some(0.33) });
        assert!(basket(&names, &books)["yes_complete_gross"].as_f64().unwrap() > 0.);
        assert!(outcome_set(&json!({"fallbackOutcome":1,"namedOutcomes":[1,2],"settledNamedOutcomes":[]})).is_none());
    }
    #[test]
    fn stale_empty_crossed_and_future_are_not_spreads() {
        let mut v = json!({"coin":"X","time":100,"levels":[[{"px":"2","sz":"1"}],[{"px":"3","sz":"2"}]]});
        assert!(read_book("X", &v, 601).is_err());
        assert!(read_book("X", &v, 99).is_err());
        assert!(read_book("X", &v, 310).is_ok());
        v["levels"][1][0]["px"] = json!("1");
        assert!(read_book("X", &v, 120).is_err());
        v["levels"] = json!([[], []]);
        assert!(read_book("X", &v, 120).is_err());
    }
}
