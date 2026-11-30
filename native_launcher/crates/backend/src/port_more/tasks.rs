//! The Tasks list (`coding_agents/epic.py::list_tasks`, `create_task`): the selected
//! project's `tasks` rows, the same ones `ducky_list_tasks` reads.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use super::{project_root, text, Fields, Out};
use crate::api::project_paths::project_slug;
use crate::api::Api;
use crate::store::plans as rows;

pub(super) async fn list_tasks(api: Arc<Api>, _args: Fields) -> Out {
    let store = api.repos.store().await.map_err(|e| e.0)?;
    let slug = project_slug(&project_root(&api).await);
    Ok(json!({"tasks": rows::task_docs(store, slug).await.map_err(|e| e.0)?}))
}

pub(super) async fn create_task(api: Arc<Api>, args: Fields) -> Out {
    let store = api.repos.store().await.map_err(|e| e.0)?;
    let slug = project_slug(&project_root(&api).await);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or_default();
    let title = Some(text(&args, "title")).filter(|t| !t.is_empty()).unwrap_or_else(|| "Untitled task".into());
    let conv_ids = args.get("conv_ids").and_then(Value::as_array).cloned().unwrap_or_default();
    let task = json!({
        "id": crate::api::uuid4().replace('-', "")[..12].to_string(),
        "title": title.trim().chars().take(200).collect::<String>(),
        "goal": text(&args, "goal").trim(),
        "created": now,
        "updated": now,
        "status": "open",
        "phases": [],
        "conv_ids": conv_ids,
        "artifacts": [],
    });
    rows::task_put(store, slug, task.clone()).await.map_err(|e| e.0)?;
    Ok(task)
}
