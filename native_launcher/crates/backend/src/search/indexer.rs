//! Keep the search index up to date with the skill packs on this PC
//! (`backend/search/indexer.py`).
//!
//! Each pack's revision (its files' stat stamp) is in `search_state`, the same text
//! Python writes: an unchanged pack is skipped, and in a changed one only rows whose text
//! changed are embedded again. Refreshes run on one background task; the reading,
//! chunking and embedding run on blocking threads, one pack at a time with a pause
//! between packs, and [`pause`] holds the task between packs.
//! The tool catalog is the one this process already holds
//! ([`crate::mcp::dispatch::index_catalog`]): indexing never lists a server, so it never
//! wakes one (Epic's is UEFN). Until the plugin hosts are up, tools report `deferred`.
//! ponytail: the strict ignore policy does not hold tool indexing back as Python's did.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tokio::sync::{watch, Notify};

use super::chunker::{self, Doc, CHUNKER_VERSION};
use super::embedder;
use crate::skills::discovery::{self, Pass, CORE_ID, PACK_FILE};
use crate::store::http::Repos;
use crate::store::pyjson::int;
use crate::store::{search as repo, Error, Result, Store};

pub const CHECK_EVERY: Duration = Duration::from_secs(30);
const DEBOUNCE: Duration = Duration::from_millis(750);
const IDLE_EXIT: Duration = Duration::from_secs(10);
/// Between two packs that were indexed: the rest of the backend gets the threads.
const PACE: Duration = Duration::from_millis(5);
const SANDBOX_RECORD_TTL_S: f64 = 6.0 * 3600.0;

/// One pack to index.
#[derive(Clone, Debug)]
pub struct PackSource {
    pub pack_id: String,
    pub root: PathBuf,
    pub manifest: Map<String, Value>,
    pub origin: String,
    pub plugin_id: String,
}

impl PackSource {
    pub fn source_key(&self) -> String {
        format!("pack:{}", self.pack_id)
    }
}

fn origin_for(manifest: &Map<String, Value>) -> String {
    match manifest.get("kind").and_then(Value::as_str).unwrap_or_default() {
        "plugin" => "plugin".into(),
        "bundled" => "shipped".into(),
        "store" => "store".into(),
        _ => {
            let subs = manifest.get("subskills").and_then(Value::as_array);
            let core = subs.and_then(|subs| subs.iter().find(|s| s["id"] == CORE_ID));
            core.map(|c| crate::skills::frontmatter::text_or_empty(c.get("origin"))).filter(|o| !o.is_empty()).unwrap_or_else(|| "user".into())
        }
    }
}

/// Every pack on this PC, packs of installed plugins that are switched off included.
pub fn live_pack_sources(pass: &Pass) -> Vec<PackSource> {
    // The last listing of a pack id wins here, as in Python's dict.
    let owned: HashMap<&str, (&str, &Path)> = pass.listed.iter().map(|(pack, plugin, path)| (pack.as_str(), (plugin.as_str(), path.as_path()))).collect();
    let mut order = pass.list_pack_ids();
    order.extend(pass.listed.iter().map(|(pack, _, _)| pack.clone()));
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for pack_id in order.into_iter().filter(|id| seen.insert(id.clone())) {
        let manifest = pass.load_pack_manifest(&pack_id);
        let root = pass.pack_roots(&pack_id).into_iter().find(|r| r.join(PACK_FILE).is_file());
        let (manifest, root) = match (manifest, root) {
            (Some(m), Some(r)) => (m, r),
            _ => {
                let Some((_, path)) = owned.get(pack_id.as_str()).filter(|(_, p)| p.join(PACK_FILE).is_file()) else { continue };
                (discovery::manifest_from_skill_dir(path, &pack_id, "plugin"), path.to_path_buf())
            }
        };
        let plugin_id = owned.get(pack_id.as_str()).map(|(p, _)| p.to_string()).filter(|p| !p.is_empty())
            .unwrap_or_else(|| crate::skills::frontmatter::text_or_empty(manifest.get("source_plugin_id")));
        out.push(PackSource { origin: origin_for(&manifest), pack_id, root, manifest, plugin_id });
    }
    out
}

/// Explicit packs `(pack_id, folder, origin, plugin_id)` (tests and the eval runner).
pub fn pack_sources_from_dirs(entries: &[(String, PathBuf, String, String)]) -> Vec<PackSource> {
    entries
        .iter()
        .filter(|(_, root, _, _)| root.join(PACK_FILE).is_file())
        .map(|(pack_id, root, origin, plugin_id)| PackSource {
            manifest: discovery::manifest_from_skill_dir(root, pack_id, if plugin_id.is_empty() { "custom" } else { "plugin" }),
            pack_id: pack_id.clone(), root: root.clone(), origin: origin.clone(), plugin_id: plugin_id.clone(),
        })
        .collect()
}

async fn model_id() -> String {
    embedder::get_async().await.map(|e| e.model_id.clone()).unwrap_or_default()
}

/// Vectors for `docs` (doc_key -> float32 bytes) and the model that made them.
async fn embed(docs: Vec<Doc>) -> (HashMap<String, Vec<u8>>, String) {
    let Some(emb) = embedder::get_async().await else { return (HashMap::new(), String::new()) };
    let model = emb.model_id.clone();
    if docs.is_empty() {
        return (HashMap::new(), model);
    }
    let vectors = tokio::task::spawn_blocking(move || {
        let texts: Vec<String> = docs.iter().map(chunker::embed_text).collect();
        docs.iter().zip(emb.encode(&texts)).map(|(d, v)| (d.doc_key.clone(), embedder::to_bytes(&v))).collect()
    })
    .await
    .unwrap_or_default();
    (vectors, model)
}

/// Write one source: only new or changed rows (and rows without a vector) are embedded.
pub async fn index_source(store: &Store, source_key: &str, docs: Vec<Doc>, revision: String, keep: Vec<String>) -> Result<Value> {
    let model = model_id().await;
    let have = repo::existing(store, source_key.into(), model.clone()).await?;
    let need: Vec<Doc> = docs
        .iter()
        .filter(|d| match have.get(&d.doc_key) {
            None => true,
            Some(row) => row[1].as_str() != Some(d.content_hash.as_str()) || (!model.is_empty() && row[2] != json!(true)),
        })
        .cloned()
        .collect();
    let (vectors, model) = embed(need).await;
    let source = repo::Source {
        source_key: source_key.into(), docs: docs.iter().map(Doc::to_value).collect(), vectors, model, revision, replace: true, keep,
    };
    repo::write_source(store, source).await
}

fn pack_revision(src: &PackSource, model: &str) -> String {
    format!("{CHUNKER_VERSION}|{model}|{}|{}|{}|{}", src.root.display(), src.origin, src.plugin_id, discovery::pack_stamp(&src.root))
}

static PAUSED: AtomicBool = AtomicBool::new(false);

/// Hold indexing between packs (true) or let it go on (false).
pub fn pause(on: bool) {
    PAUSED.store(on, Ordering::Relaxed);
}

/// Index every pack whose revision moved; with `prune`, drop packs that are gone.
pub async fn index_packs(store: &Store, sources: Vec<PackSource>, prune: bool) -> Result<Value> {
    let model = model_id().await;
    let states = repo::states(store).await?;
    let (mut packs, mut skipped, mut added, mut changed, mut removed) = (0, 0, 0, 0, 0);
    let current: HashSet<String> = sources.iter().map(PackSource::source_key).collect();
    for src in sources {
        while PAUSED.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let key = src.source_key();
        let (rev_src, rev_model) = (src.clone(), model.clone());
        let revision = tokio::task::spawn_blocking(move || pack_revision(&rev_src, &rev_model))
            .await
            .map_err(|_| Error("reading a pack panicked".into()))?;
        let stored = states.get(&key).and_then(|s| s[0].as_str()).unwrap_or_default();
        if stored == revision && repo::count_source(store, key.clone()).await? > 0 {
            skipped += 1;
            continue;
        }
        let docs = tokio::task::spawn_blocking(move || chunker::pack_docs(&src.pack_id, &src.root, &src.manifest, &src.origin, &src.plugin_id))
            .await
            .map_err(|_| Error("chunking a pack panicked".into()))?;
        let res = index_source(store, &key, docs, revision, vec![]).await?;
        packs += 1;
        added += int(&res["added"]);
        changed += int(&res["changed"]);
        removed += int(&res["removed"]);
        tokio::time::sleep(PACE).await;
    }
    if prune {
        let mut keys: Vec<String> = states.keys().cloned().collect();
        keys.extend(repo::source_keys(store).await?);
        for key in keys.into_iter().filter(|k| k.starts_with("pack:") && !current.contains(k)) {
            removed += repo::drop_source(store, key).await? as i64;
        }
    }
    Ok(json!({"packs": packs, "skipped": skipped, "added": added, "changed": changed, "removed": removed}))
}

/// The tool catalog to index: its rows (with `owner_label`), its revision, and the tool
/// prefixes of the nested servers switched on.
pub struct ToolCatalog {
    pub rows: Vec<Value>,
    pub revision: String,
    pub enabled_prefixes: HashSet<String>,
}

pub const TOOLS_SOURCE: &str = "tools";

/// Write the tool rows when the catalog moved. A nested server that is switched on but not
/// listed now (slow, or not asked yet this run) keeps its last rows.
pub async fn index_tools(store: &Store, catalog: ToolCatalog) -> Result<Value> {
    let model = model_id().await;
    let revision = format!("{CHUNKER_VERSION}|{model}|{}", catalog.revision);
    let states = repo::states(store).await?;
    let stored = states.get(TOOLS_SOURCE).and_then(|state| state[0].as_str());
    if stored == Some(revision.as_str()) && repo::count_source(store, TOOLS_SOURCE.into()).await? > 0 {
        return Ok(json!({"skipped": 1}));
    }
    let docs = chunker::tool_docs(&catalog.rows);
    let named: HashSet<String> = docs.iter().map(|d| d.doc_key.clone()).collect();
    let unlisted_on = |key: &String| {
        !named.contains(key) && key.strip_prefix("tool:").and_then(|name| name.split_once("__")).is_some_and(|(prefix, _)| catalog.enabled_prefixes.contains(prefix))
    };
    let keep: Vec<String> = repo::existing(store, TOOLS_SOURCE.into(), model).await?.keys().filter(|key| unlisted_on(key)).cloned().collect();
    index_source(store, TOOLS_SOURCE, docs, revision, keep).await
}

/// Vectors for rows that have none for this model (a model change).
/// ponytail: sealed plugin records are filled by the Python sidecar, which holds their keys.
pub async fn fill_missing_vectors(store: &Store) -> Result<usize> {
    let model = model_id().await;
    if model.is_empty() {
        return Ok(0);
    }
    let docs: Vec<Doc> = repo::missing_vectors(store, model, 5000).await?.iter().map(Doc::from_value).collect();
    if docs.is_empty() {
        return Ok(0);
    }
    let hashes: HashMap<String, String> = docs.iter().map(|d| (d.doc_key.clone(), d.content_hash.clone())).collect();
    let (vectors, model) = embed(docs).await;
    repo::set_vectors(store, vectors.into_iter().collect(), model, Some(hashes)).await
}

/// The plugins switched on, from the settings.
pub async fn enabled_plugins(repos: &Repos) -> HashSet<String> {
    let setting = match repos.settings().await {
        Ok(settings) => settings.load_fields().await.ok().and_then(|f| f.get("enabled_uefn_plugins").cloned()),
        Err(_) => None,
    };
    let appdata = repos.data_dir().to_path_buf();
    tokio::task::spawn_blocking(move || discovery::enabled_plugins(&appdata, setting.as_ref().filter(|v| !v.is_null()))).await.unwrap_or_default()
}

/// One skills pass over this PC, off the async workers.
pub async fn pass(repos: &Repos) -> Pass {
    let enabled = enabled_plugins(repos).await;
    let appdata = repos.data_dir().to_path_buf();
    tokio::task::spawn_blocking(move || Pass::new(&appdata, &enabled)).await.unwrap_or_else(|_| Pass::with_bundled(Path::new(""), &HashSet::new(), None))
}

/// Index every changed pack now; what it did.
pub async fn refresh_now(repos: &Repos) -> Value {
    let started = Instant::now();
    let mut report = Map::new();
    match repos.store().await {
        Err(e) => {
            report.insert("packs_error".into(), json!(e.0));
        }
        Ok(store) => {
            let pass = pass(repos).await;
            let sources = tokio::task::spawn_blocking(move || live_pack_sources(&pass)).await.unwrap_or_default();
            match index_packs(store, sources, true).await {
                Ok(packs) => report.insert("packs".into(), packs),
                Err(e) => report.insert("packs_error".into(), json!(e.0)),
            };
            match crate::mcp::dispatch::index_catalog().await {
                None => {
                    report.insert("tools".into(), json!({"deferred": 1}));
                }
                Some(catalog) => match index_tools(store, catalog).await {
                    Ok(tools) => {
                        report.insert("tools".into(), tools);
                    }
                    Err(e) => {
                        report.insert("tools_error".into(), json!(e.0));
                    }
                },
            }
            if let Ok(filled) = fill_missing_vectors(store).await {
                report.insert("filled".into(), json!(filled));
            }
            if let Ok(stale) = repo::drop_stale_sandbox_records(store, SANDBOX_RECORD_TTL_S).await {
                report.insert("stale_sandbox_records".into(), json!(stale));
            }
        }
    }
    report.insert("seconds".into(), json!((started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0));
    report.insert("at".into(), json!(crate::store::now()));
    let report = Value::Object(report);
    if let Ok(mut state) = STATE.lock() {
        state.last_report = report.clone();
    }
    report
}

// --------------------------------------------------------------------------- background

#[derive(Default)]
struct State {
    worker: bool,
    wanted: bool,
    running: bool,
    last_check: Option<Instant>,
    last_report: Value,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Mutex::default);
static WAKE: Notify = Notify::const_new();
/// True while a refresh is wanted or running.
static BUSY: LazyLock<watch::Sender<bool>> = LazyLock::new(|| watch::channel(false).0);

/// Background indexing; the parity tests switch it off (DUCKY_SEARCH_AUTOINDEX=0).
pub fn autoindex_enabled() -> bool {
    std::env::var("DUCKY_SEARCH_AUTOINDEX").map_or(true, |v| v.trim() != "0")
}

/// Schedule a background refresh (debounced); returns at once.
pub fn request_refresh(repos: &Arc<Repos>) {
    if !autoindex_enabled() {
        return;
    }
    let start = {
        let Ok(mut state) = STATE.lock() else { return };
        state.wanted = true;
        !std::mem::replace(&mut state.worker, true)
    };
    BUSY.send_replace(true);
    if start {
        tokio::spawn(worker(Arc::clone(repos)));
    }
    WAKE.notify_one();
}

async fn worker(repos: Arc<Repos>) {
    loop {
        if tokio::time::timeout(IDLE_EXIT, WAKE.notified()).await.is_err() {
            let Ok(mut state) = STATE.lock() else { return };
            if !state.wanted {
                state.worker = false;
                return;
            }
        }
        tokio::time::sleep(DEBOUNCE).await;
        if let Ok(mut state) = STATE.lock() {
            state.wanted = false;
            state.running = true;
        }
        refresh_now(&repos).await;
        if let Ok(mut state) = STATE.lock() {
            state.running = false;
            state.last_check = Some(Instant::now());
            if !state.wanted {
                BUSY.send_replace(false);
            }
        }
    }
}

pub fn is_running() -> bool {
    STATE.lock().is_ok_and(|s| s.running || s.wanted)
}

/// Before a search: refresh when stale; wait up to `wait` when the index is empty.
pub async fn maybe_refresh(repos: &Arc<Repos>, wait: Duration) {
    let stale = STATE.lock().is_ok_and(|s| !s.running && !s.wanted && s.last_check.is_none_or(|at| at.elapsed() >= CHECK_EVERY));
    if stale {
        request_refresh(repos);
    }
    if !wait.is_zero() && is_running() {
        let mut busy = BUSY.subscribe();
        let _ = tokio::time::timeout(wait, busy.wait_for(|on| !on)).await;
    }
}

pub fn last_report() -> Value {
    STATE.lock().map(|s| s.last_report.clone()).unwrap_or(Value::Null)
}

/// What Settings shows: rows per kind, vectors, the model, when it last indexed.
pub async fn status(repos: &Repos) -> Value {
    let mut out = Map::new();
    out.insert("ok".into(), json!(true));
    out.insert("running".into(), json!(is_running()));
    let model = tokio::task::spawn_blocking(embedder::model_status).await.unwrap_or(json!({}));
    out.extend(model.as_object().cloned().unwrap_or_default());
    let counts = match repos.store().await {
        Ok(store) => repo::counts(store).await,
        Err(e) => Err(e),
    };
    match counts {
        Ok(counts) => out.extend(counts.as_object().cloned().unwrap_or_default()),
        Err(e) => {
            out.insert("ok".into(), json!(false));
            out.insert("error".into(), json!(format!("Error: {}", e.0)));
        }
    }
    let report = last_report();
    if report.as_object().is_some_and(|r| !r.is_empty()) {
        out.insert("last_report".into(), report);
    }
    Value::Object(out)
}

/// Drop every derived row (plugin records stay) and index everything again, in the background.
pub async fn rebuild(repos: &Arc<Repos>) -> Result<Value> {
    repo::wipe(repos.store().await?).await?;
    request_refresh(repos);
    Ok(json!({"ok": true, "started": true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, description: &str) -> Value {
        json!({"name": name, "description": description, "owner_label": "UEFN Ducky"})
    }

    #[tokio::test]
    #[allow(clippy::disallowed_methods)] // a temp folder of its own
    async fn tools_are_indexed_and_found_and_an_unlisted_servers_rows_stay() {
        let dir = std::env::temp_dir().join(format!("ducky-tool-index-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let repos = Repos::new(dir.clone());
        let store = repos.store().await.unwrap();
        let rows = vec![tool("workspace_compile_verse", "Build the island's Verse code."), tool("epic__spawn_actor", "Place one actor in the level."), tool("other__old_tool", "Gone soon.")];
        let first = ToolCatalog { rows, revision: "r1".into(), enabled_prefixes: HashSet::new() };
        let done = index_tools(store, first).await.unwrap();
        assert_eq!(done["added"], 3, "{done}");
        let again = ToolCatalog { rows: vec![tool("workspace_compile_verse", "Build the island's Verse code.")], revision: "r1".into(), enabled_prefixes: HashSet::new() };
        assert_eq!(index_tools(store, again).await.unwrap(), json!({"skipped": 1}), "an unchanged catalog is not written again");

        let allowed: HashSet<String> = ["workspace_compile_verse", "epic__spawn_actor"].map(String::from).into();
        let found = super::super::query::search_tools(store, "compile verse", allowed, 5).await.unwrap();
        assert_eq!(found.first().map(String::as_str), Some("workspace_compile_verse"), "{found:?}");

        // Epic is switched on but not listed this time: its row stays; the other server's goes.
        let on: HashSet<String> = ["epic".to_string()].into();
        let later = ToolCatalog { rows: vec![tool("workspace_compile_verse", "Build the island's Verse code.")], revision: "r2".into(), enabled_prefixes: on };
        index_tools(store, later).await.unwrap();
        let kept = repo::tool_names(store).await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(kept, vec!["epic__spawn_actor".to_string(), "workspace_compile_verse".to_string()]);
    }
}
