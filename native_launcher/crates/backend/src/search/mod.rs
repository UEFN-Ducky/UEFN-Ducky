//! The skill and tool search index (`backend/search/`): rows from skill packs
//! ([`chunker`]), their vectors ([`embedder`]), keeping them current ([`indexer`]) and
//! ranked queries ([`query`]). The rows live in `ducky.db` (`store::search`).
//!
//! Panel methods: `search_query`, `search_status`, `search_rebuild`, and Search in
//! Files ([`workspace`]). Agent tools
//! ([`tools`]): the Verse digest search ([`verse_digests`]).

pub mod chunker;
pub mod embedder;
pub mod hints;
pub mod indexer;
pub mod query;
pub mod verse_digests;
pub mod workspace;

pub use verse_digests::tools;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use crate::api::{Api, Method, Reach};
use crate::store::pyjson::{int, pystr, truthy};
use crate::store::search as repo;

type Fields = Map<String, Value>;

pub fn methods() -> HashMap<&'static str, Method> {
    let mut methods = HashMap::from([
        ("search_query", Method { run: |api, args| Box::pin(search_query(api, args)), reach: Reach::Anyone }),
        ("search_status", Method { run: |api, args| Box::pin(search_status(api, args)), reach: Reach::Anyone }),
        ("search_rebuild", Method { run: |api, args| Box::pin(search_rebuild(api, args)), reach: Reach::Anyone }),
    ]);
    methods.extend(workspace::methods());
    methods
}

fn text_arg(args: &Fields, name: &str) -> String {
    args.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// Ranked skills or tools for the app's own search boxes (every installed one).
pub async fn search_query(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let text = text_arg(&args, "text");
    let kind = Some(text_arg(&args, "kind").trim().to_lowercase()).filter(|k| !k.is_empty()).unwrap_or_else(|| "skills".into());
    let limit = args.get("limit").filter(|v| truthy(v)).map_or(20, int).clamp(1, 50) as usize;
    let rows = async {
        let store = api.repos.store().await?;
        let wait = if repo::has_docs(store).await? { Duration::ZERO } else { Duration::from_secs(2) };
        indexer::maybe_refresh(&api.repos, wait).await;
        let mut ctx = query::Context { enabled_plugins: Some(indexer::enabled_plugins(&api.repos).await), ..query::Context::default() };
        let mut ask = query::Ask::skills(&text, limit);
        if kind == "tools" {
            ctx.allowed_tools = Some(repo::tool_names(store).await?.into_iter().collect());
            ask.kinds = query::TOOL_KINDS.map(String::from).to_vec();
        }
        query::search(store, ask, &ctx).await
    }
    .await;
    Ok(match rows {
        Ok(rows) => json!({"ok": true, "results": rows}),
        // The box falls back to plain filtering.
        Err(e) => json!({"ok": false, "error": format!("Error: {}", e.0), "results": []}),
    })
}

pub async fn search_status(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(indexer::status(&api.repos).await)
}

pub async fn search_rebuild(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    indexer::rebuild(&api.repos).await.map_err(|e| e.0)
}

/// Test-only `/__rs/search/<what>`: the chunker, the model and the index on what a test
/// gives them.
pub fn routes(api: Arc<Api>) -> Router {
    Router::new().route("/__rs/search/{what}", post(probe)).with_state(api)
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().map(pystr).collect()).unwrap_or_default()
}

async fn probe(State(api): State<Arc<Api>>, Path(what): Path<String>, Json(body): Json<Value>) -> Json<Value> {
    let answer: Result<Value, String> = async {
        let blocking = |work: Box<dyn FnOnce() -> Value + Send>| async move { tokio::task::spawn_blocking(work).await.map_err(|_| "panicked".to_string()) };
        match what.as_str() {
            "manifest" => {
                let (root, pack, kind) = (PathBuf::from(pystr(&body["root"])), pystr(&body["pack_id"]), pystr(&body["kind"]));
                blocking(Box::new(move || Value::Object(crate::skills::discovery::manifest_from_skill_dir(&root, &pack, &kind)))).await
            }
            "pack_docs" => {
                let b = body.clone();
                blocking(Box::new(move || {
                    let manifest = b["manifest"].as_object().cloned().unwrap_or_default();
                    let docs = chunker::pack_docs(&pystr(&b["pack_id"]), &PathBuf::from(pystr(&b["root"])), &manifest, b["origin"].as_str().unwrap_or_default(), b["plugin_id"].as_str().unwrap_or_default());
                    Value::Array(docs.iter().map(chunker::Doc::to_value).collect())
                }))
                .await
            }
            "embed" => {
                let texts = strings(&body["texts"]);
                blocking(Box::new(move || match embedder::get() {
                    None => Value::Null,
                    Some(emb) => json!({"model": emb.model_id, "vectors": emb.encode(&texts)}),
                }))
                .await
            }
            "index_packs" => {
                let entries: Vec<(String, PathBuf, String, String)> = body["entries"]
                    .as_array()
                    .map(|a| a.iter().map(|e| (pystr(&e[0]), PathBuf::from(pystr(&e[1])), pystr(&e[2]), pystr(&e[3]))).collect())
                    .unwrap_or_default();
                let sources = tokio::task::spawn_blocking(move || indexer::pack_sources_from_dirs(&entries)).await.map_err(|_| "panicked".to_string())?;
                let store = api.repos.store().await.map_err(|e| e.0)?;
                indexer::index_packs(store, sources, truthy(&body["prune"])).await.map_err(|e| e.0)
            }
            "search" => {
                let store = api.repos.store().await.map_err(|e| e.0)?;
                let text = pystr(&body["text"]);
                let limit = match int(&body["limit"]) { n if n > 0 => n as usize, _ => 8 };
                let mut ask = query::Ask::skills(&text, limit);
                if body["kinds"].is_array() {
                    ask.kinds = strings(&body["kinds"]);
                }
                ask.use_keywords = body.get("use_keywords").is_none_or(truthy);
                ask.use_meaning = body.get("use_meaning").is_none_or(truthy);
                let ctx = query::Context { allowed_tools: body["allowed_tools"].is_array().then(|| strings(&body["allowed_tools"]).into_iter().collect::<HashSet<_>>()), ..query::Context::default() };
                query::search(store, ask, &ctx).await.map(Value::Array).map_err(|e| e.0)
            }
            "pack_sources" => {
                let pass = indexer::pass(&api.repos).await;
                blocking(Box::new(move || {
                    let rows = indexer::live_pack_sources(&pass).into_iter().map(|s| {
                        json!({"pack_id": s.pack_id, "root": s.root.display().to_string(), "origin": s.origin, "plugin_id": s.plugin_id, "manifest": s.manifest})
                    });
                    Value::Array(rows.collect())
                }))
                .await
            }
            "skill_hint" => {
                let conv = body["conv"].as_object().cloned();
                let limit = match int(&body["limit"]) { n if n > 0 => n as usize, _ => 3 };
                Ok(Value::String(hints::skill_hint(&api, &pystr(&body["text"]), conv.as_ref(), truthy(&body["from_workflow"]), limit).await))
            }
            _ => Err(format!("no probe {what}")),
        }
    }
    .await;
    Json(match answer {
        Ok(result) => json!({"ok": true, "result": result}),
        Err(error) => json!({"ok": false, "error": error}),
    })
}
