//! Skill packs (`backend/skills/`) and project memory (`backend/memory/project.py`).
//!
//! Panel methods: `get_skill_pack_files`, `get_skill_pack_graph` and the project memory
//! calls `list_memory_entries`, `get_memory_entry`, `save_memory_entry`,
//! `delete_memory_entry`.
//! ponytail: skill authoring, archives and seeding (create/delete/save/import/export,
//! `get_skill_info`, which seeds first) stay with the Python sidecar; port them here
//! when the sidecar goes.

pub mod catalog;
pub mod discovery;
pub mod frontmatter;
pub mod memory;

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use crate::api::{Api, Method, Reach};
use crate::search::indexer;
use crate::store::pyjson::{pystr, truthy};
use crate::store::Store;

type Fields = Map<String, Value>;

pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::from([
        ("get_skill_pack_files", Method { run: |api, args| Box::pin(get_skill_pack_files(api, args)), reach: Reach::Anyone }),
        ("get_skill_pack_graph", Method { run: |api, args| Box::pin(get_skill_pack_graph(api, args)), reach: Reach::Anyone }),
        ("list_memory_entries", Method { run: |api, args| Box::pin(list_memory_entries(api, args)), reach: Reach::Anyone }),
        ("get_memory_entry", Method { run: |api, args| Box::pin(get_memory_entry(api, args)), reach: Reach::Anyone }),
        ("save_memory_entry", Method { run: |api, args| Box::pin(save_memory_entry(api, args)), reach: Reach::Anyone }),
        ("delete_memory_entry", Method { run: |api, args| Box::pin(delete_memory_entry(api, args)), reach: Reach::Anyone }),
    ])
}

fn text_arg(args: &Fields, name: &str) -> String {
    args.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

async fn on_pass<T: Send + 'static>(api: &Api, work: impl FnOnce(&discovery::Pass) -> T + Send + 'static) -> Result<T, String> {
    let pass = indexer::pass(&api.repos).await;
    tokio::task::spawn_blocking(move || work(&pass)).await.map_err(|_| "skills pass panicked".to_string())
}

async fn pack_answer(api: Arc<Api>, args: Fields, graph: bool) -> Result<Value, String> {
    let pack_id = text_arg(&args, "pack_id");
    let asked = pack_id.clone();
    let found = on_pass(&api, move |pass| if graph { catalog::get_skill_pack_graph(pass, &asked) } else { catalog::get_skill_pack_files(pass, &asked) }).await?;
    Ok(match found {
        Ok(info) => {
            let mut out = Map::from_iter([("ok".to_string(), Value::Bool(true))]);
            out.extend(info);
            Value::Object(out)
        }
        Err(error) => json!({"ok": false, "error": error, "pack_id": pack_id}),
    })
}

pub async fn get_skill_pack_files(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    pack_answer(api, args, false).await
}

pub async fn get_skill_pack_graph(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    pack_answer(api, args, true).await
}

/// The project a memory call is about: the one named, else the open one.
async fn memory_root(api: &Api, args: &Fields) -> Result<String, String> {
    if let Some(root) = args.get("project_root").filter(|v| !v.is_null()) {
        return Ok(pystr(root));
    }
    let settings = api.repos.settings().await.map_err(|e| e.0)?.load_fields().await.map_err(|e| e.0)?;
    Ok(settings.get("uefn_project_root").filter(|v| truthy(v)).map(pystr).unwrap_or_default())
}

async fn store(api: &Api) -> Result<&Store, String> {
    api.repos.store().await.map_err(|e| e.0)
}

fn refused(error: String) -> Value {
    json!({"ok": false, "error": error})
}

pub async fn list_memory_entries(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let root = memory_root(&api, &args).await?;
    let entries = memory::list_entries(store(&api).await?, &root).await?;
    let dir = api.repos.data_dir().join("memory").join("projects").join(memory::project_id(&root));
    Ok(json!({"ok": true, "entries": entries, "dir": dir.display().to_string()}))
}

pub async fn get_memory_entry(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (root, name) = (memory_root(&api, &args).await?, text_arg(&args, "name"));
    Ok(match memory::read_entry(store(&api).await?, &name, &root).await {
        Ok(Some(entry)) => json!({"ok": true, "entry": entry}),
        Ok(None) => refused(format!("No memory entry named {}", crate::store::pyjson::repr(&Value::from(name)))),
        Err(error) => refused(error),
    })
}

pub async fn save_memory_entry(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let root = memory_root(&api, &args).await?;
    let [name, content, description, author] = ["name", "content", "description", "author"].map(|k| text_arg(&args, k));
    Ok(match memory::save_entry(store(&api).await?, &name, &content, &description, &author, &root, None).await {
        Ok(entry) => json!({"ok": true, "entry": entry}),
        Err(error) => refused(error),
    })
}

pub async fn delete_memory_entry(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (root, name) = (memory_root(&api, &args).await?, text_arg(&args, "name"));
    Ok(match memory::delete_entry(store(&api).await?, &name, &root).await {
        Ok(deleted) => json!({"ok": true, "deleted": deleted}),
        Err(error) => refused(error),
    })
}

/// Test-only `/__rs/skills/<what>`: the catalog on this PC's packs and memory appends.
pub fn routes(api: Arc<Api>) -> Router {
    Router::new().route("/__rs/skills/{what}", post(probe)).with_state(api)
}

async fn probe(State(api): State<Arc<Api>>, Path(what): Path<String>, Json(body): Json<Value>) -> Json<Value> {
    let pystr = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let answer: Result<Value, String> = async {
        match what.as_str() {
            // The packs, and how many plugin-tree walks listing them took.
            "list_skill_packs" => {
                let include_text = truthy(&body["include_text"]);
                let before = discovery::TREE_WALKS.load(Ordering::Relaxed);
                let packs = on_pass(&api, move |pass| catalog::list_skill_packs(pass, include_text)).await?;
                Ok(json!({"packs": packs, "tree_walks": discovery::TREE_WALKS.load(Ordering::Relaxed) - before}))
            }
            "read_subskill_body" => {
                let (pack, sub) = (pystr(&body["pack_id"]), pystr(&body["subskill_id"]));
                Ok(on_pass(&api, move |pass| catalog::read_subskill_body(pass, &pack, &sub)).await?.map_or(Value::Null, Value::from))
            }
            "append_memory" => {
                let [name, text, author, description, root] = ["name", "text", "author", "description", "project_root"].map(|k| pystr(&body[k]));
                memory::append_entry(store(&api).await?, &name, &text, &author, &description, &root).await
            }
            "save_memory" => {
                let [name, content, description, author, root] = ["name", "content", "description", "author", "project_root"].map(|k| pystr(&body[k]));
                let private = body["private"].as_bool();
                memory::save_entry(store(&api).await?, &name, &content, &description, &author, &root, private).await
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
