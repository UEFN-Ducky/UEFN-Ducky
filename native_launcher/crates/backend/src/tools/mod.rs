//! The built-in MCP tools the Rust backend runs itself.
//!
//! [`table`] is what the MCP server (`crate::mcp`) reads: a tool in it runs here, every
//! other built-in tool still passes through to Python. A tool's name, description and
//! input schema are never written here: they come from `tool_contract.json`, the snapshot
//! of the Python registry (`tests/parity/test_tools_contract.py` keeps it current), so
//! both backends list the same tools.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use crate::api::router::Answer;
use crate::api::{Api, Method};

/// Who is calling: bound by the MCP server from the session, never from tool arguments.
#[derive(Clone, Debug, Default)]
pub struct Ctx {
    /// The calling chat, empty for a client with no chat.
    pub conv_id: String,
    /// The chat's open project, when it has one.
    pub project_root: Option<PathBuf>,
}

/// A tool's run: its arguments by name. `Ok(Value::String)` is the tool's text, any
/// other value its structured result; `Err` is the tool's error text.
pub type Run = fn(Arc<Api>, Ctx, Map<String, Value>) -> Answer;

pub struct Tool {
    pub run: Run,
}

/// `{name: {description, input}}` of every built-in tool, Python's and Rust's alike.
pub static CONTRACT: LazyLock<Map<String, Value>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../../../ducky_app/backend/tools/tool_contract.json")).expect("tool_contract.json")
});

/// The tools that run here. Empty until a tool's parity test passes on Rust.
pub fn table() -> HashMap<&'static str, Tool> {
    HashMap::new()
}

/// A tool as `tools/list` shows it, from the contract.
pub fn listing(name: &str) -> Option<Value> {
    let tool = CONTRACT.get(name)?;
    Some(json!({"name": name, "description": tool["description"], "inputSchema": tool["input"]}))
}

/// Run one tool of [`table`]; `None` when it is not here (the caller passes it through).
pub async fn call(api: Arc<Api>, ctx: Ctx, name: &str, args: Map<String, Value>) -> Option<Result<Value, String>> {
    let run = TABLE.get(name)?.run;
    Some(run(api, ctx, args).await)
}

static TABLE: LazyLock<HashMap<&'static str, Tool>> = LazyLock::new(table);

/// The tools' panel methods: none, they are reached through MCP.
pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::new()
}

/// Parity test routes: `GET /__rs/tools/list`, and `POST /__rs/tools/call/{name}` with
/// `{"args": {...}, "conv_id": "", "project_root": ""}`.
pub fn routes(api: Arc<Api>) -> Router {
    Router::new()
        .route("/__rs/tools/list", get(list))
        .route("/__rs/tools/call/{name}", post(test_call))
        .with_state(api)
}

async fn list() -> Json<Value> {
    let mut names: Vec<&str> = TABLE.keys().copied().collect();
    names.sort_unstable();
    Json(json!({"ok": true, "tools": names.into_iter().filter_map(listing).collect::<Vec<_>>()}))
}

async fn test_call(State(api): State<Arc<Api>>, Path(name): Path<String>, Json(body): Json<Value>) -> Json<Value> {
    let args = body["args"].as_object().cloned().unwrap_or_default();
    let root = body["project_root"].as_str().filter(|root| !root.is_empty()).map(PathBuf::from);
    let ctx = Ctx { conv_id: body["conv_id"].as_str().unwrap_or_default().to_string(), project_root: root };
    Json(match call(api, ctx, &name, args).await {
        None => json!({"ok": false, "error": format!("{name} is not a Rust tool")}),
        Some(Ok(result)) => json!({"ok": true, "result": result}),
        Some(Err(error)) => json!({"ok": false, "error": error}),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_rust_tool_is_in_the_contract() {
        assert!(super::CONTRACT.contains_key("workspace_read_file"));
        for name in super::table().keys() {
            assert!(super::listing(name).is_some(), "{name} is not in tool_contract.json");
        }
    }

    #[test]
    fn a_listing_carries_the_contract_schema() {
        let tool = super::listing("workspace_read_file").expect("in the contract");
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert!(tool["description"].as_str().is_some_and(|text| !text.is_empty()));
        assert!(super::listing("no_such_tool").is_none());
    }
}
