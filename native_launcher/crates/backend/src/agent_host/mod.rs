//! The G4 gap ports: Python backend modules from `backend/agent`, `frontend/agent_host`,
//! `backend/automations` and `backend/workspace` that had no Rust.
//!
//! `batching` is the per-chat event batcher (`frontend/agent_host/batching.py`), `editor_prefs`
//! the Workflows editor's settings file, `play` the play-test workflow nodes
//! (`workflow_uefn_step`), `uefn_window` its window nodes (open, launch, close, restart and
//! wait for UEFN), `run_folders` the folders a workflow run lends its agents.
//! `attachments` parses a message's attachments and sizes its file text, `context_memory`
//! folds a chat's older turns into its summary.
//! The agent-host process itself (pipe, supervisor, steer host, tool server) stays Python: Rust
//! turns run as tasks in this process.

pub mod attachments;
pub mod batching;
pub mod context_memory;
pub mod editor_prefs;
pub mod play;
pub mod run_folders;
pub mod uefn_window;

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::Path;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use crate::api::{Api, Method, Reach};

/// The panel methods these ports answer, by their names in `api_contract.json`.
pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::from([
        (
            "workflow_editor_prefs",
            Method { run: |api, _args| Box::pin(async move { Ok::<Value, String>(editor_prefs::get_method(api.repos.data_dir())) }), reach: Reach::Anyone },
        ),
        (
            "set_workflow_editor_prefs",
            Method { run: |api, args| Box::pin(async move { Ok::<Value, String>(editor_prefs::set_method(api.repos.data_dir(), &args)) }), reach: Reach::Anyone },
        ),
        ("workflow_uefn_step", Method { run: |api, args| Box::pin(play::workflow_uefn_step(api, args)), reach: Reach::Window }),
    ])
}

/// The parity tests' probes, only under the tests: `/__rs/agent_host/attachments`,
/// `/__rs/agent_host/context_memory`,
/// `/__rs/agent_host/batching`,
/// `/__rs/agent_host/run_folders/{what}` and `/__rs/agent_host/method/{name}` (one of
/// [`methods`], called directly).
pub fn routes(api: Arc<Api>) -> Router {
    if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_none() {
        return Router::new();
    }
    let folders = {
        let api = Arc::clone(&api);
        move |Path(what): Path<String>, Json(body): Json<Value>| {
            let api = Arc::clone(&api);
            async move { Json(run_folders::probe(api.repos.data_dir(), &what, &body)) }
        }
    };
    let method = move |Path(name): Path<String>, Json(body): Json<Value>| {
        let api = Arc::clone(&api);
        async move {
            let Some(found) = methods().remove(name.as_str()) else { return Json(json!({"error": format!("no method {name}")})) };
            let args = body.as_object().cloned().unwrap_or_else(Map::new);
            Json(match (found.run)(api, args).await {
                Ok(answer) => json!({"answer": answer}),
                Err(why) => json!({"error": why}),
            })
        }
    };
    Router::new()
        .route("/__rs/agent_host/attachments", post(|Json(body): Json<Value>| async move { Json(attachments::probe(&body)) }))
        .route("/__rs/agent_host/context_memory", post(|Json(body): Json<Value>| async move { Json(context_memory::probe(&body).await) }))
        .route("/__rs/agent_host/batching", post(|Json(body): Json<Value>| async move { Json(batching::probe(&body)) }))
        .route("/__rs/agent_host/run_folders/{what}", post(folders))
        .route("/__rs/agent_host/method/{name}", post(method))
}
