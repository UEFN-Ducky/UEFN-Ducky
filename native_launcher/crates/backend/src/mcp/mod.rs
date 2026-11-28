//! The MCP server agents connect to ([`server`]), its calls' time limits ([`limits`]) and
//! its link to the Python tool server ([`passthrough`]). No panel method lives here.
//!
//! Tools that move to Rust come from `crate::tools` (R4-T) — the shape agreed for it:
//! `tools::catalog() -> Vec<Value>` (finished, lean tools/list rows) and
//! `tools::run(name, &args, &identity) -> Option<impl Future<Output = Value>>` (a
//! CallToolResult body; None = not a Rust tool, so it passes through).

pub mod limits;
pub mod passthrough;
pub mod server;

use std::collections::HashMap;
use std::sync::Arc;

use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::api::{Api, Method};

pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::new()
}

/// Test routes: `/mcp` itself, and `/__rs/mcp/limit` (a call's limit and the words an
/// agent hears past it, for any name and arguments).
pub fn routes(_api: Arc<Api>) -> Router {
    let limit = |Json(body): Json<Value>| async move {
        let name = body["name"].as_str().unwrap_or_default();
        let args = body.get("arguments").cloned().unwrap_or(json!({}));
        let inner = limits::inner_name(name, &args);
        let limit = limits::call_limit(name, inner, false);
        Json(json!({"inner": inner, "limit": limit, "message": limit.map(|l| limits::timed_out_message(inner, l))}))
    };
    server::router().merge(Router::new().route("/__rs/mcp/limit", post(limit)))
}
