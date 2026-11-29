//! Skill packs (`backend/skills/`) and project memory (`backend/memory/project.py`).
//!
//! Panel methods: the Skills studio's ([`panel`]) and its AI drafts ([`draft`]), `get_skill_pack_files`,
//! `get_skill_pack_graph` and the project memory calls `list_memory_entries`,
//! `get_memory_entry`, `save_memory_entry`, `delete_memory_entry`, `get_memory_settings`.

pub mod archive;
pub mod authoring;
pub mod catalog;
pub mod discovery;
pub mod draft;
pub mod frontmatter;
pub mod memory;
pub mod panel;
pub mod revision;
pub mod seeding;
pub mod selection;
pub mod skill_index;
pub mod tools;

pub use tools::tools;

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use crate::api::{Api, Method, Reach};
use crate::search::indexer;
use crate::store::pyjson::{int, pystr, truthy};
use crate::store::Store;

type Fields = Map<String, Value>;

pub fn methods() -> HashMap<&'static str, Method> {
    let mut all = panel::methods();
    all.extend(draft::methods());
    all.extend([
        ("get_skill_pack_files", Method { run: |api, args| Box::pin(get_skill_pack_files(api, args)), reach: Reach::Anyone }),
        ("get_skill_pack_graph", Method { run: |api, args| Box::pin(get_skill_pack_graph(api, args)), reach: Reach::Anyone }),
        ("list_memory_entries", Method { run: |api, args| Box::pin(list_memory_entries(api, args)), reach: Reach::Anyone }),
        ("get_memory_entry", Method { run: |api, args| Box::pin(get_memory_entry(api, args)), reach: Reach::Anyone }),
        ("save_memory_entry", Method { run: |api, args| Box::pin(save_memory_entry(api, args)), reach: Reach::Anyone }),
        ("delete_memory_entry", Method { run: |api, args| Box::pin(delete_memory_entry(api, args)), reach: Reach::Anyone }),
        ("get_memory_settings", Method { run: |api, args| Box::pin(get_memory_settings(api, args)), reach: Reach::Anyone }),
    ]);
    all
}

pub(crate) fn text_arg(args: &Fields, name: &str) -> String {
    args.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// Run `work` off the async workers on one skills pass (one plugin-tree walk).
pub(crate) async fn on_pass<T: Send + 'static>(api: &Api, work: impl FnOnce(&discovery::Pass) -> T + Send + 'static) -> Result<T, String> {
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

/// The memory part of the Agent settings, and what the index costs in a prompt.
/// ponytail: `set_memory_settings` (Python: `save_agent_settings` + this) waits for
/// `save_agent_settings` in `api/settings.rs`.
pub async fn get_memory_settings(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    let s = crate::api::settings::load(&api).await?;
    let or = |key: &str, default: i64| if truthy(s.get(key)) { int(s.get(key)) } else { default };
    let root = if truthy(s.get("uefn_project_root")) { pystr(s.get("uefn_project_root")) } else { String::new() };
    let entries = memory::list_entries(store(&api).await?, &root).await?;
    let index = memory::index_markdown(&entries, 60, or("memory_index_max_chars", 8_000).max(0) as usize, "", "");
    Ok(json!({
        "ok": true,
        "memory_auto_compress": truthy(s.get("memory_auto_compress")),
        "prompt_dedupe_exact_blocks": truthy(s.get("prompt_dedupe_exact_blocks")),
        "memory_keep_last_messages": or("memory_keep_last_messages", 20),
        "memory_compress_messages": or("memory_compress_messages", 40),
        "memory_compress_tokens": or("memory_compress_tokens", 80_000),
        "memory_index_max_chars": or("memory_index_max_chars", 8_000),
        "memory_summary_model": if truthy(s.get("memory_summary_model")) { pystr(s.get("memory_summary_model")) } else { String::new() },
        "index_est_tokens": memory::estimate_tokens(&index),
        "index_chars": index.chars().count(),
    }))
}

/// Test-only `/__rs/skills/<what>`: the catalog, seeding, the skill index, selections and
/// project memory's appends and index on what a test gives them.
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
            "index_markdown" => {
                let entries = memory::list_entries(store(&api).await?, &pystr(&body["project_root"])).await?;
                let n = |k: &str, d: i64| (if body[k].is_null() { d } else { int(&body[k]) }).max(0) as usize;
                Ok(memory::index_markdown(&entries, n("max_entries", 60), n("max_chars", 3_000), &pystr(&body["task"]), &pystr(&body["private_author"])).into())
            }
            "suggest_entries" => {
                let entries = memory::list_entries(store(&api).await?, &pystr(&body["project_root"])).await?;
                let limit = if body["limit"].is_null() { 3 } else { int(&body["limit"]).max(0) as usize };
                Ok(memory::suggest_entries(&entries, &pystr(&body["text"]), limit).into())
            }
            // A seed, and how many plugin-tree walks it took.
            "seed" => {
                let (force, version) = (truthy(&body["force"]), pystr(&body["app_version"]));
                let before = discovery::TREE_WALKS.load(Ordering::Relaxed);
                let (logs, changed) = on_pass(&api, move |pass| seeding::seed_skill_packs(pass, force, &version)).await?;
                Ok(json!({"logs": logs, "changed": changed, "tree_walks": discovery::TREE_WALKS.load(Ordering::Relaxed) - before}))
            }
            "skill_prompt" => {
                let b = body.clone();
                on_pass(&api, move |pass| {
                    let installed = pass.list_pack_ids();
                    let sel = selection::merge(b.get("enabled_packs"), b.get("enabled_subskills"), b.get("disabled_packs"), &installed);
                    let allow = b.get("allow").filter(|v| v.is_object()).map(|v| selection::normalize_subskills(Some(v)));
                    skill_index::build_skill_prompt(pass, &sel, &allow, truthy(&b["compact"]))
                })
                .await
                .map(Value::from)
            }
            "skill_read_subskill" => {
                let b = body.clone();
                on_pass(&api, move |pass| {
                    let denied: Vec<String> = b["denied"].as_array().map(|a| a.iter().map(|v| v.as_str().unwrap_or_default().to_string()).collect()).unwrap_or_default();
                    let allow = b.get("allow").filter(|v| v.is_object()).map(|v| selection::normalize_subskills(Some(v)));
                    let text = |k: &str| b[k].as_str().unwrap_or_default().to_string();
                    skill_index::skill_read_subskill(pass, &text("pack_id"), &text("subskill_id"), &text("section"), &denied, &allow)
                })
                .await?
                .map(Value::from)
            }
            "selection" => {
                let b = body.clone();
                on_pass(&api, move |pass| {
                    let installed = pass.list_pack_ids();
                    let sel = match (b["conv"].as_object(), b["settings"].as_object()) {
                        (Some(conv), Some(settings)) => selection::for_conversation(conv, settings, &installed),
                        _ => selection::merge(b.get("enabled_packs"), b.get("enabled_subskills"), b.get("disabled_packs"), &installed),
                    };
                    sel.to_value(&installed)
                })
                .await
            }
            // A model's draft answer, read as the Skills studio reads it.
            "parse_draft" => match body["fallback_label"].as_str() {
                Some(label) => draft::parse_subskill_draft(&pystr(&body["text"]), label),
                None => draft::parse_draft(&pystr(&body["text"])),
            },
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
