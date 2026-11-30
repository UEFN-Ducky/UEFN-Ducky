//! The `uefn` plugin tools (`@plugin_mcp_tool("uefn")`) that `tools_uefn/simple.rs` leaves to
//! Python because their body does more than one listener send: hints, Lore checks, refusal
//! memory, waits. Same shape as [`crate::tools_uefn::table`], so the MCP server merges it
//! the same way; every call still goes through the listener bridge
//! ([`crate::tools_uefn::spec::send`]).

pub mod ai;
pub mod assets;
pub mod editor;
pub mod fortnite_client;
pub mod level;
pub mod scene;
pub mod umg;
pub mod verse_fields;
pub mod verse_stats;

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use axum::extract::Path;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::api::{Api, Method};
use crate::tools::{Called, Run};

/// Every tool here, by name.
pub fn table() -> HashMap<&'static str, Run> {
    let mut table = HashMap::new();
    table.extend(assets::tools());
    table.extend(level::tools());
    table.extend(verse_fields::tools());
    table.extend(umg::tools());
    table.extend(scene::tools());
    table.extend(editor::tools());
    table.extend(ai::tools());
    table.extend(fortnite_client::tools());
    table
}

static TABLE: LazyLock<HashMap<&'static str, Run>> = LazyLock::new(table);

/// One call of a tool here; `None` = not one of these.
pub fn run(name: &str, args: &Value, identity: &Value) -> Option<Called> {
    let args = if args.is_object() { args.clone() } else { json!({}) };
    TABLE.get(name).map(|run| run(args, identity.clone()))
}

/// No panel methods: the tools are reached through MCP.
pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::new()
}

/// Parity test routes (test builds only): `POST /__rs/tools_ext/call/{name}` with
/// `{"args", "identity", "port"}` (`port`: the stand-in listener's), and
/// `POST /__rs/tools_ext/probe/{what}` for the pure parts.
pub fn routes(_api: Arc<Api>) -> Router {
    if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_none() {
        return Router::new();
    }
    let call = |Path(name): Path<String>, Json(body): Json<Value>| async move {
        if let Some(port) = body["port"].as_u64() {
            crate::bridge::listener::listener().set_port(port as u16);
        }
        let identity = body.get("identity").cloned().unwrap_or(json!({}));
        Json(match run(&name, &body["args"], &identity) {
            Some(called) => called.await,
            None => json!({"error": format!("{name} is not a tools_ext tool")}),
        })
    };
    let probe = |Path(what): Path<String>, Json(body): Json<Value>| async move { Json(probe(&what, &body)) };
    Router::new().route("/__rs/tools_ext/call/{name}", post(call)).route("/__rs/tools_ext/probe/{what}", post(probe))
}

fn probe(what: &str, body: &Value) -> Value {
    match what {
        "compile_entry" => verse_stats::compile_entry(&body["codes"], &body["files"], 0.0),
        // The refusal answer asked twice in a row: `[first, second]` (null: no refusal).
        "no_answer" => assets::probe_no_answer(body),
        other => json!({"error": format!("no probe {other}")}),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn no_tool_here_is_in_another_table() {
        let theirs = crate::tools::table();
        let uefn = crate::tools_uefn::table();
        for name in super::table().keys() {
            assert!(!theirs.contains_key(name) && !uefn.contains_key(name), "{name} is in two tables");
            assert!(!crate::tools::CONTRACT.contains_key(*name), "{name} is a contract tool");
        }
    }
}
