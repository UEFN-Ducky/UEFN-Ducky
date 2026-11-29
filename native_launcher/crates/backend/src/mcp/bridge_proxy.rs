//! Nested servers' tools on the agents' one MCP server (`backend/mcp_plugins/bridge_proxy.py`):
//! listed as `prefix__tool`, except on-demand servers (every one but Epic's and rows with
//! `on_demand: false`), whose tools stay findable with `ducky_get_tools` and callable with
//! `ducky_call_tool`. Listing them all sent every schema to every agent, and Codex refuses a
//! server whose `tools/list` passes 2048.
//!
//! `backend/mcp_plugins/session_owner.py` has no port: it keeps the Python SDK's task-bound
//! transport contexts in one task and runs a server's calls one at a time. [`super::nested`]
//! holds no such contexts and sends each call as its own request, so a hung call holds only
//! itself; queueing them again would add a wait Rust removed.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use super::nested::EPIC_MCP_SERVER_ID;
use super::registry;
use crate::store::Store;

/// `on_demand_server_ids`: the servers left out of `tools/list`.
pub fn on_demand_server_ids(servers: &Map<String, Value>) -> HashSet<String> {
    servers.iter().filter(|(sid, block)| block.is_object() && *sid != EPIC_MCP_SERVER_ID && block["on_demand"] != false).map(|(sid, _)| sid.clone()).collect()
}

/// `_listed_tools`: `tools` without those of on-demand servers.
pub fn listed_tools(tools: Vec<Value>, hidden: &HashSet<String>) -> Vec<Value> {
    if hidden.is_empty() {
        return tools;
    }
    tools.into_iter().filter(|t| !registry::parse_plugin_tool(t["name"].as_str().unwrap_or_default()).is_some_and(|(sid, _)| hidden.contains(&sid))).collect()
}

/// A proxied tool's `tools/list` row: its nested description (else its name), annotations
/// and `_meta`, and the `(params, pretty)` input every proxy takes.
pub fn proxy_row(tool: &Value) -> Value {
    let name = tool["name"].as_str().unwrap_or_default();
    let description = tool["description"].as_str().filter(|d| !d.is_empty()).unwrap_or(name).trim();
    let mut row = json!({
        "name": name,
        "description": if description.is_empty() { name } else { description },
        "inputSchema": {
            "properties": {
                "params": {"anyOf": [{"additionalProperties": true, "type": "object"}, {"type": "null"}], "default": null, "title": "Params"},
                "pretty": {"default": false, "title": "Pretty", "type": "boolean"},
            },
            "title": "_toolArguments",
            "type": "object",
        },
    });
    for key in ["annotations", "_meta"] {
        if let Some(v) = tool.get(key).filter(|v| !v.is_null()) {
            row[key] = v.clone();
        }
    }
    row
}

/// `normalize_server_id`.
pub fn normalize_server_id(server_id: &str) -> Result<String, String> {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[a-z][a-z0-9_-]{0,63}$").expect("pattern"));
    let sid = server_id.trim().to_lowercase().replace(' ', "_");
    if RE.is_match(&sid) {
        Ok(sid)
    } else {
        Err(format!("Invalid server id: '{server_id}'"))
    }
}

/// `set_server_on_demand`: list this server's tools (false) or keep them on demand (true).
/// Hand-off: Python's save also refuses enabled HTTP servers sharing a port; that check
/// is the servers store's (`mcp/servers.rs`).
pub async fn set_server_on_demand(store: &Store, server_id: &str, on_demand: bool) -> Value {
    let sid = match normalize_server_id(server_id) {
        Ok(sid) => sid,
        Err(e) => return json!({"ok": false, "error": e}),
    };
    let Ok(mut servers) = crate::store::misc::mcp_servers_get(store).await else { return json!({"ok": false, "error": format!("unknown MCP server: {sid}")}) };
    let Some(block) = servers.get_mut(&sid).and_then(Value::as_object_mut) else { return json!({"ok": false, "error": format!("unknown MCP server: {sid}")}) };
    if on_demand {
        block.remove("on_demand");
    } else {
        block.insert("on_demand".into(), json!(false));
    }
    if let Err(e) = crate::store::misc::mcp_servers_replace(store, servers).await {
        return json!({"ok": false, "error": e.0});
    }
    json!({"ok": true, "server_id": sid, "on_demand": on_demand})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epic_and_listed_rows_show_and_the_rest_wait_on_demand() {
        let servers: Map<String, Value> = serde_json::from_value(json!({"unreal-mcp": {}, "blender": {}, "unity": {"on_demand": false}, "odd": "x"})).unwrap();
        assert_eq!(on_demand_server_ids(&servers), HashSet::from(["blender".to_string()]));
        registry::rebuild(&[json!({"id": "blender"}), json!({"id": "unity"})]);
        let tools = vec![json!({"name": "blender__a"}), json!({"name": "unity__b"}), json!({"name": "ping"})];
        let names: Vec<Value> = listed_tools(tools, &on_demand_server_ids(&servers)).into_iter().map(|t| t["name"].clone()).collect();
        assert_eq!(names, [json!("unity__b"), json!("ping")]);
        assert_eq!(proxy_row(&json!({"name": "unity__b", "description": " "}))["description"], "unity__b");
        assert_eq!(normalize_server_id(" My Server "), Ok("my_server".into()));
        assert!(normalize_server_id("1x").is_err());
    }
}
