//! The panel methods R2 had left (`frontend/ui_web/panel_api*.py`, `remote_link/`, `lag/`),
//! and the Verse editor's test routes.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::Value;

use crate::api::{Api, Method};
use crate::verse_editor::agent_sync;

/// This area's panel methods.
pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::new()
}

/// Parity test routes: `POST /__rs/agent_sync/{what}` (`agent_sync::probe`).
/// ponytail: `verse_editor` has no slot in `lib.rs`'s area list, so its route rides here.
pub fn routes(api: Arc<Api>) -> Router {
    let sync = |State(api): State<Arc<Api>>, Path(what): Path<String>, Json(body): Json<Value>| async move { Json(agent_sync::probe(&api, &what, &body).await) };
    Router::new().route("/__rs/agent_sync/{what}", post(sync)).with_state(api)
}
