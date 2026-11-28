//! The UEFN listener bridge: its HTTP client ([`listener`]) and the editor lease every
//! write takes ([`gateway`]), and a Verse build's save-first step ([`save_first`]). No panel method lives here; Epic's and the person's nested
//! MCP servers are `crate::mcp::nested`.

pub mod gateway;
pub mod listener;
pub mod save_first;

use std::collections::HashMap;
use std::sync::Arc;

use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::api::{Api, Method};

pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::new()
}

/// Test routes: one listener command on a stand-in listener's port, its health, and the lease.
pub fn routes(_api: Arc<Api>) -> Router {
    let send = |Json(body): Json<Value>| async move {
        let client = listener::listener();
        if let Some(port) = body["port"].as_u64().and_then(|p| u16::try_from(p).ok()) {
            if port != client.port() {
                client.set_port(port);
            }
        }
        let timeout = body["timeout"].as_f64().unwrap_or(listener::REQUEST_TIMEOUT_S);
        let params = body.get("params").cloned().unwrap_or(json!({}));
        let sent = client.send(body["chat"].as_str().unwrap_or_default(), body["command"].as_str().unwrap_or_default(), &params, timeout).await;
        Json(match sent {
            Ok(result) => json!({"ok": true, "result": result}),
            Err(e) => json!({"ok": false, "kind": e.kind(), "error": e.message()}),
        })
    };
    let health = |Json(body): Json<Value>| async move {
        let client = listener::listener();
        if let Some(port) = body["port"].as_u64().and_then(|p| u16::try_from(p).ok()) {
            client.set_port(port);
        }
        Json(json!({"health": client.health(body["timeout"].as_f64().unwrap_or(1.0)).await}))
    };
    let lease = |Json(body): Json<Value>| async move {
        let taken = gateway::try_lease(body["chat"].as_str().unwrap_or_default(), body["op"].as_str().unwrap_or_default()).await;
        Json(json!({"taken": taken, "holder": gateway::lease_holder().await}))
    };
    // A build or push's save-first step, with `work` standing in for the workflow request.
    let save_first = |Json(body): Json<Value>| async move {
        if let Some(port) = body["port"].as_u64().and_then(|p| u16::try_from(p).ok()) {
            listener::listener().set_port(port);
        }
        let ran = save_first::around(body["command"].as_str().unwrap_or_default(), async { true }).await;
        Json(json!({"ran": ran}))
    };
    Router::new()
        .route("/__rs/bridge/save_first", post(save_first))
        .route("/__rs/bridge/send", post(send))
        .route("/__rs/bridge/health", post(health))
        .route("/__rs/bridge/lease", post(lease))
}
