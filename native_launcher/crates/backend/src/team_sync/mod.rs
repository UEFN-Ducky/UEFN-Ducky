//! Team sync's core side: the background rounds ([`scheduler`], `sync_scheduler.py`) and
//! team folders' declarations and helpers ([`folders`], `team_folders.py`). The engine
//! behind both (Ducky Account) is a Store plugin backend and stays in the sidecar.

pub mod folders;
pub mod scheduler;

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::Path;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::Value;

use crate::api::{Api, Method};

/// No panel calls of its own: team panel methods go to the sidecar (`plugins::panel_methods`).
pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::new()
}

/// Under the parity tests: `POST /__rs/team_sync/{scheduler|folders}/{function}`.
pub fn routes(_api: Arc<Api>) -> Router {
    Router::new()
        .route("/__rs/team_sync/scheduler/{function}", post(|Path(function): Path<String>, Json(body): Json<Value>| async move { Json(scheduler::probe(&function, &body)) }))
        .route("/__rs/team_sync/folders/{function}", post(|Path(function): Path<String>, Json(body): Json<Value>| async move { Json(folders::probe(&function, &body)) }))
}
