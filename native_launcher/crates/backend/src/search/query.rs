//! Ranked search over the skill and tool index (`backend/search/query.py`): keywords
//! (FTS5 bm25, top 50) and meaning (cosine, top 50) fused by reciprocal rank (k=60), an
//! exact pack / sub-skill id or tool name pinned first, then the rows the caller may not
//! use dropped and at most two rows kept per sub-skill.
//!
//! ponytail: plugin records (`kind = 'record'`) are not searched here: they are sealed per
//! account and only the plugin API (Python sidecar) asks for them.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};

use regex::Regex;
use serde_json::{json, Map, Value};

use super::{chunker, embedder};
use crate::store::pyjson::{pystr, truthy};
use crate::store::{search as repo, Error, Result, Store};

pub const SKILL_KINDS: [&str; 3] = ["pack", "subskill", "section"];
pub const TOOL_KINDS: [&str; 1] = ["tool"];
const CANDIDATES: usize = 50;
const RRF_K: f64 = 60.0;
const PER_SUBSKILL: usize = 2;

static ID_PAIR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*([a-z][a-z0-9_-]{0,63})\s*/\s*([a-z][a-z0-9_-]{0,63})\s*$").expect("pair"));
static ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9_-]{0,63}$").expect("id"));
static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[A-Za-z0-9_\-]+").expect("name"));

/// What the caller may see. `allowed_tools` None: no tool rows. `enabled_plugins` None:
/// every plugin's rows.
#[derive(Default, Clone)]
pub struct Context {
    pub allowed_tools: Option<HashSet<String>>,
    pub disabled_packs: HashSet<String>,
    pub enabled_subskills: Option<HashMap<String, HashSet<String>>>,
    pub enabled_plugins: Option<HashSet<String>>,
}

fn s<'a>(doc: &'a Value, name: &str) -> &'a str {
    doc[name].as_str().unwrap_or_default()
}

impl Context {
    fn plugin_on(&self, plugin_id: &str) -> bool {
        plugin_id.is_empty() || self.enabled_plugins.as_ref().is_none_or(|on| on.contains(plugin_id))
    }

    pub fn allows(&self, doc: &Value) -> bool {
        match s(doc, "kind") {
            "record" => false,
            "tool" => self.allowed_tools.as_ref().is_some_and(|names| names.contains(s(doc, "tool_name"))),
            kind => {
                let pack = s(doc, "pack_id");
                let mut ok = !self.disabled_packs.contains(pack) && self.plugin_on(s(doc, "plugin_id"));
                if ok && (kind == "subskill" || kind == "section") {
                    if let Some(selection) = &self.enabled_subskills {
                        let always = doc["meta"].get("always_on").is_some_and(truthy);
                        ok = selection.get(pack).is_none_or(|allow| always || allow.contains(s(doc, "subskill_id")));
                    }
                }
                ok
            }
        }
    }
}

/// Every vector of one model at one index revision.
struct Matrix {
    key: (String, String),
    ids: Vec<i64>,
    kinds: Vec<String>,
    data: Vec<f32>,
    dim: usize,
}

static MATRIX: Mutex<Option<Arc<Matrix>>> = Mutex::new(None);

/// What [`MATRIX`] holds, for the memory report.
pub fn held() -> usize {
    let kept = MATRIX.lock().unwrap_or_else(|e| e.into_inner());
    kept.as_ref().map_or(0, |m| m.data.capacity() * 4 + m.ids.capacity() * 8 + m.kinds.iter().map(|kind| kind.capacity() + 24).sum::<usize>())
}

/// One load at a time: after an index change, concurrent searches wait for one read.
static LOADING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn cached(key: &(String, String)) -> Option<Arc<Matrix>> {
    MATRIX.lock().ok()?.as_ref().filter(|m| &m.key == key).cloned()
}

async fn matrix(store: &Store, model: &str) -> Result<Arc<Matrix>> {
    let key = (model.to_string(), repo::revision_token(store).await?);
    if let Some(m) = cached(&key) {
        return Ok(m);
    }
    let _one = LOADING.lock().await;
    if let Some(m) = cached(&key) {
        return Ok(m);
    }
    let (ids, kinds, blob) = repo::load_vectors(store, model.to_string(), String::new(), None).await?;
    let built = tokio::task::spawn_blocking(move || {
        let data: Vec<f32> = blob.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
        let dim = if ids.is_empty() { 1 } else { data.len() / ids.len() };
        Matrix { key, ids, kinds, data, dim }
    })
    .await
    .map_err(|_| Error("loading the vectors panicked".into()))?;
    let built = Arc::new(built);
    if let Ok(mut slot) = MATRIX.lock() {
        *slot = Some(Arc::clone(&built));
    }
    Ok(built)
}

/// Top `limit` rows by cosine among `kinds`.
async fn meaning(store: &Store, text: &str, kinds: &[String], limit: usize) -> Result<Vec<(i64, f64)>> {
    let Some(emb) = embedder::get_async().await else { return Ok(vec![]) };
    let m = matrix(store, &emb.model_id).await?;
    if m.ids.is_empty() || m.dim != emb.dim {
        return Ok(vec![]);
    }
    let (text, kinds) = (text.to_string(), kinds.to_vec());
    tokio::task::spawn_blocking(move || {
        let q = emb.encode(&[text]).remove(0);
        if q.iter().all(|x| *x == 0.0) {
            return vec![];
        }
        let mut scores: Vec<(usize, f32)> = m
            .data
            .chunks_exact(m.dim)
            .enumerate()
            .map(|(i, row)| {
                let score = if kinds.contains(&m.kinds[i]) { row.iter().zip(&q).map(|(a, b)| a * b).sum() } else { -2.0 };
                (i, score)
            })
            .collect();
        scores.sort_by(|a, b| b.1.total_cmp(&a.1));
        scores.into_iter().take(limit).filter(|(_, score)| *score > -1.0).map(|(i, score)| (m.ids[i], f64::from(score))).collect()
    })
    .await
    .map_err(|_| Error("the meaning search panicked".into()))
}

async fn pins(store: &Store, text: &str, kinds: &[String]) -> Result<Vec<i64>> {
    let mut out: Vec<i64> = Vec::new();
    let raw = text.trim();
    let lower = raw.to_lowercase();
    let find = |kind: &str, pack: &str, sub: &str, tool: &str, title: &str| repo::find_ids(store, kind.into(), pack.into(), sub.into(), tool.into(), title.into());
    if kinds.iter().any(|k| SKILL_KINDS.contains(&k.as_str())) {
        if let Some(m) = ID_PAIR.captures(&lower) {
            out.extend(find("subskill", &m[1], &m[2], "", "").await?);
        } else if ID.is_match(&lower) {
            out.extend(find("pack", &lower, "", "", "").await?);
        }
    }
    if kinds.iter().any(|k| k == "tool") {
        let mut seen = HashSet::new();
        for name in NAME.find_iter(raw).map(|m| m.as_str()).filter(|n| seen.insert(*n)) {
            if name.contains('_') || name == raw {
                out.extend(find("tool", "", "", name, "").await?);
            }
        }
        // A request that spells a tool's name in plain words ("run a workflow" -> run_workflow).
        let spelled = repo::title_words(raw);
        if spelled.contains(' ') {
            let same = find("tool", "", "", "", &spelled).await?;
            if same.len() <= 3 {
                out.extend(same);
            }
        }
    }
    let mut seen = HashSet::new();
    out.retain(|id| seen.insert(*id));
    Ok(out)
}

pub fn read_call(doc: &Value) -> String {
    let (pack, sub) = (s(doc, "pack_id"), s(doc, "subskill_id"));
    match s(doc, "kind") {
        "tool" => format!("ducky_get_tools(name=\"{}\")", pystr(&doc["tool_name"])),
        "pack" => format!("skill_read_subskill(pack_id=\"{pack}\", subskill_id=\"core\")"),
        "section" if !s(doc, "section").is_empty() => {
            format!("skill_read_subskill(pack_id=\"{pack}\", subskill_id=\"{sub}\", section=\"{}\")", s(doc, "section").replace('"', "'"))
        }
        "subskill" | "section" => format!("skill_read_subskill(pack_id=\"{pack}\", subskill_id=\"{sub}\")"),
        _ => String::new(),
    }
}

/// Python's `round(x, n)`: the exact value correctly rounded, as `{:.n}` prints it.
fn round(x: f64, n: usize) -> f64 {
    format!("{x:.n$}").parse().unwrap_or(x)
}

fn result(doc: &Value, score: f64, kw_rank: Option<usize>, cos: Option<f64>) -> Map<String, Value> {
    let meta = &doc["meta"];
    let desc = || meta.get("description").filter(|v| truthy(v)).map(pystr).unwrap_or_default();
    let kind = s(doc, "kind");
    let text = match kind {
        "tool" => desc(),
        "subskill" => Some(desc()).filter(|d| !d.is_empty()).unwrap_or_else(|| chunker::snippet(s(doc, "body"))),
        _ => chunker::snippet(s(doc, "body")),
    };
    let mut row = Map::new();
    row.insert("kind".into(), json!(kind));
    row.insert("title".into(), json!(s(doc, "title")));
    row.insert("where".into(), json!(s(doc, "path")));
    row.insert("snippet".into(), json!(chunker::snippet(&text)));
    row.insert("score".into(), json!(round(score, 5)));
    if kind == "tool" {
        row.insert("tool".into(), doc["tool_name"].clone());
    } else {
        row.insert("pack".into(), doc["pack_id"].clone());
        if kind != "pack" {
            row.insert("subskill".into(), doc["subskill_id"].clone());
        }
        if kind == "section" {
            row.insert("section".into(), doc["section"].clone());
        }
    }
    if truthy(&doc["plugin_id"]) {
        row.insert("plugin".into(), doc["plugin_id"].clone());
    }
    let call = read_call(doc);
    if !call.is_empty() {
        row.insert("read".into(), json!(call));
    }
    row.insert("match".into(), json!({"keyword_rank": kw_rank, "meaning": cos.map(|c| round(c, 4))}));
    row
}

/// How a search ranks.
pub struct Ask<'a> {
    pub text: &'a str,
    pub kinds: Vec<String>,
    pub limit: usize,
    pub use_keywords: bool,
    pub use_meaning: bool,
}

impl<'a> Ask<'a> {
    pub fn skills(text: &'a str, limit: usize) -> Ask<'a> {
        Ask { text, kinds: SKILL_KINDS.map(String::from).to_vec(), limit, use_keywords: true, use_meaning: true }
    }
}

/// The fused ranking and the rows it names, all read at one index revision (a rebuild
/// in between re-uses ids for unrelated rows, so a moved revision reads again).
async fn ranked(store: &Store, ask: &Ask<'_>, kinds: &[String], limit: usize) -> Result<(Vec<i64>, HashMap<i64, f64>, HashMap<i64, usize>, HashMap<i64, f64>, Map<String, Value>)> {
    let text = ask.text.trim();
    let mut tries = 0;
    loop {
        tries += 1;
        let before = repo::revision_token(store).await?;
        let keyword = if ask.use_keywords { repo::keyword(store, text.into(), kinds.to_vec(), CANDIDATES as i64, String::new(), None).await? } else { vec![] };
        let cosine = if ask.use_meaning { meaning(store, text, kinds, CANDIDATES).await.unwrap_or_default() } else { vec![] };
        let (w_kw, w_mean) = if kinds == TOOL_KINDS { (1.0, 0.75) } else { (1.0, 1.0) };
        let mut order: Vec<i64> = Vec::new();
        let mut fused: HashMap<i64, f64> = HashMap::new();
        let mut add = |id: i64, w: f64, rank: usize, fused: &mut HashMap<i64, f64>| {
            if !fused.contains_key(&id) {
                order.push(id);
            }
            *fused.entry(id).or_insert(0.0) += w / (RRF_K + rank as f64 + 1.0);
        };
        let (mut kw_rank, mut cos) = (HashMap::new(), HashMap::new());
        for (rank, (id, _)) in keyword.iter().enumerate() {
            add(*id, w_kw, rank, &mut fused);
            kw_rank.insert(*id, rank + 1);
        }
        for (rank, (id, score)) in cosine.iter().enumerate() {
            add(*id, w_mean, rank, &mut fused);
            cos.insert(*id, *score);
        }
        let pinned = pins(store, text, kinds).await?;
        let top = 1.0 + fused.values().copied().fold(0.0, f64::max);
        for (i, id) in pinned.iter().enumerate() {
            if !fused.contains_key(id) {
                order.push(*id);
            }
            fused.insert(*id, top + (pinned.len() - i) as f64);
        }
        order.sort_by(|a, b| fused[b].total_cmp(&fused[a]));
        order.truncate((limit * 6).max(60));
        let docs = repo::get_docs(store, order.clone(), None).await?;
        if tries >= 3 || repo::revision_token(store).await? == before {
            return Ok((order, fused, kw_rank, cos, docs));
        }
    }
}

/// Ranked rows for `ask.text` that `ctx` allows; [] when nothing matches.
pub async fn search(store: &Store, ask: Ask<'_>, ctx: &Context) -> Result<Vec<Value>> {
    let mut kinds: Vec<String> = ask.kinds.iter().filter(|k| repo::KINDS.contains(&k.as_str())).cloned().collect();
    if kinds.is_empty() {
        kinds = SKILL_KINDS.map(String::from).to_vec();
    }
    let limit = ask.limit.clamp(1, 50);
    if ask.text.trim().is_empty() {
        return Ok(vec![]);
    }
    let (order, fused, kw_rank, cos, docs) = ranked(store, &ask, &kinds, limit).await?;
    let mut out = Vec::new();
    let mut per_sub: HashMap<(String, String), usize> = HashMap::new();
    let mut reads: HashSet<String> = HashSet::new();
    for id in order {
        let Some(doc) = docs.get(&id.to_string()) else { continue };
        let kind = s(doc, "kind");
        if !kinds.iter().any(|k| k == kind) || !ctx.allows(doc) {
            continue;
        }
        if kind == "subskill" || kind == "section" {
            let n = per_sub.entry((pystr(&doc["pack_id"]), pystr(&doc["subskill_id"]))).or_insert(0);
            if *n >= PER_SUBSKILL {
                continue;
            }
            *n += 1;
        }
        let row = result(doc, fused[&id], kw_rank.get(&id).copied(), cos.get(&id).copied());
        let read = row.get("read").and_then(Value::as_str).unwrap_or_default().to_string();
        // A pack and its core sub-skill open with the same call: list it once.
        if !read.is_empty() && reads.contains(&read) {
            continue;
        }
        reads.insert(read);
        out.push(Value::Object(row));
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

/// `search_tools`: tool rows only, limited to `allowed` (the caller's catalog); the tool
/// names, best first.
pub async fn search_tools(store: &Store, text: &str, allowed: HashSet<String>, limit: usize) -> Result<Vec<String>> {
    let ask = Ask { text, kinds: TOOL_KINDS.map(String::from).to_vec(), limit, use_keywords: true, use_meaning: true };
    let ctx = Context { allowed_tools: Some(allowed), ..Context::default() };
    Ok(search(store, ask, &ctx).await?.iter().filter_map(|row| row["tool"].as_str().map(String::from)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding_and_calls_are_pythons() {
        assert_eq!(round(0.0163934426, 5), 0.01639);
        assert_eq!(round(2.5, 0), 2.0);
        let doc = json!({"kind": "section", "pack_id": "vfx", "subskill_id": "niagara", "section": "Say \"hi\""});
        assert_eq!(read_call(&doc), "skill_read_subskill(pack_id=\"vfx\", subskill_id=\"niagara\", section=\"Say 'hi'\")");
        let ctx = Context { enabled_plugins: Some(HashSet::new()), ..Context::default() };
        assert!(!ctx.allows(&json!({"kind": "pack", "pack_id": "p", "plugin_id": "off"})));
        assert!(ctx.allows(&json!({"kind": "pack", "pack_id": "p", "plugin_id": ""})));
        assert!(!ctx.allows(&json!({"kind": "tool", "tool_name": "x"})));
    }
}
